//! 인터넷을 **주는** 폰: USB 프레임 ↔ 실제 인터넷(`std::net`) 중계.
//!
//! 클라이언트가 `MSG_TCP_OPEN` 을 보내면 실제 `TcpStream` 을 열어 양방향으로 복사하고,
//! `MSG_UDP_OPEN`/`MSG_UDP_DGRAM` 은 세션마다 `UdpSocket` 을 하나씩 열어 중계한다.
//! USB 파이프는 신뢰할 수 있는 바이트 스트림으로 보므로 TCP 재전송은 하지 않는다.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4, TcpStream, UdpSocket};
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::frame::{self, msg, Frame};
use crate::linkio::LinkWriter;
use crate::log::Log;
use crate::stats::Stats;
use crate::util::fmt_ip;

/// 한 프레임에 담는 최대 바이트 — 32KB(프로토콜 2 상대).
///
/// 예전에는 1400 이었다. 그러면 `Mutex` 잠금·`flush()` 가 1.4KB 마다 한 번씩 일어나
/// 작은 파일 하나 받는 데도 잠금이 수천 번 일어났다.
const MAX_CHUNK: usize = 32 * 1024;

/// 구버전(프로토콜 1) 상대에게 쓸 프레임 크기 — 1600바이트 프레임까지만 받는다.
const LEGACY_CHUNK: usize = 1400;

fn chunk_for(stats: &Stats) -> usize {
    if stats.peer_ver.load(Ordering::Relaxed) >= frame::PROTO_VER {
        MAX_CHUNK
    } else {
        LEGACY_CHUNK
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ServerConfig {
    pub connect_timeout: Duration,
    pub udp_idle: Duration,
}

impl Default for ServerConfig {
    fn default() -> Self {
        ServerConfig {
            connect_timeout: Duration::from_secs(6),
            udp_idle: Duration::from_secs(120),
        }
    }
}

enum TcpCmd {
    Data(Vec<u8>),
    Close,
}

enum Sess {
    Tcp { tx: mpsc::Sender<TcpCmd> },
    Udp { tx: mpsc::Sender<Vec<u8>> },
}

pub struct Server {
    link: Arc<LinkWriter>,
    stats: Arc<Stats>,
    log: Arc<dyn Log>,
    sessions: Arc<Mutex<HashMap<u32, Sess>>>,
    cfg: ServerConfig,
    last_ping: Mutex<Instant>,
}

impl Server {
    pub fn new(link: Arc<LinkWriter>, stats: Arc<Stats>, log: Arc<dyn Log>, cfg: ServerConfig) -> Self {
        Server {
            link,
            stats,
            log,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            cfg,
            last_ping: Mutex::new(Instant::now()),
        }
    }

    pub fn hello(&self) {
        let _ = self
            .link
            .send(msg::HELLO, 0, &frame::hello_payload(frame::ROLE_SERVER));
    }

    pub fn on_frame(&self, f: &Frame) {
        match f.typ {
            msg::TCP_OPEN => {
                let Some((ip, port)) = frame::parse_open(&f.payload) else { return };
                if self.contains(f.session) {
                    return;
                }
                self.spawn_tcp(f.session, ip, port);
            }
            msg::TCP_DATA => {
                self.with_tcp(f.session, |tx| {
                    let _ = tx.send(TcpCmd::Data(f.payload.clone()));
                });
            }
            msg::TCP_CLOSE => {
                self.with_tcp(f.session, |tx| {
                    let _ = tx.send(TcpCmd::Close);
                });
                self.remove_session(f.session);
            }
            msg::UDP_OPEN => {
                let Some((ip, port)) = frame::parse_open(&f.payload) else { return };
                if self.contains(f.session) {
                    return;
                }
                self.spawn_udp(f.session, ip, port);
            }
            msg::UDP_DGRAM => {
                let mut ok = false;
                self.with_udp(f.session, |tx| {
                    ok = tx.send(f.payload.clone()).is_ok();
                });
                if !ok {
                    self.remove_session(f.session);
                }
            }
            msg::PING => {
                let _ = self.link.send(msg::PONG, 0, &f.payload);
            }
            msg::PONG => {
                if let Some(sent) = frame::parse_ping(&f.payload) {
                    let now = crate::util::now_ms();
                    if now >= sent {
                        self.stats.rtt_ms.store((now - sent).min(9_999) as u32, Ordering::Relaxed);
                    }
                }
            }
            msg::HELLO => {
                if let Some(&role) = f.payload.get(1) {
                    self.stats.peer_role.store(role, Ordering::Relaxed);
                    self.log.line(&format!(
                        "상대 폰 연결됨 — {}",
                        if role == frame::ROLE_SERVER {
                            "인터넷 주기(서버)"
                        } else {
                            "인터넷 받기(클라이언트)"
                        }
                    ));
                }
                self.note_peer_version(f);
                let _ = self
                    .link
                    .send(msg::HELLO_ACK, 0, &frame::hello_payload(frame::ROLE_SERVER));
            }
            msg::HELLO_ACK => {
                if let Some(&role) = f.payload.get(1) {
                    self.stats.peer_role.store(role, Ordering::Relaxed);
                }
                self.note_peer_version(f);
            }
            _ => {}
        }
    }

    /// 1초에 한 번: 연결 수 갱신, 5초마다 PING.
    pub fn tick(&self) {
        let n = self.sessions.lock().map(|s| s.len()).unwrap_or(0) as i32;
        self.stats.conns.store(n, Ordering::Relaxed);
        let mut ping = false;
        if let Ok(mut last) = self.last_ping.lock() {
            if last.elapsed() >= Duration::from_secs(5) {
                *last = Instant::now();
                ping = true;
            }
        }
        if ping {
            let _ = self
                .link
                .send(msg::PING, 0, &frame::ping_payload(crate::util::now_ms()));
        }
    }

    pub fn session_count(&self) -> usize {
        self.sessions.lock().map(|s| s.len()).unwrap_or(0)
    }

    // -- 내부 --------------------------------------------------------------

    /// HELLO/HELLO_ACK 의 첫 바이트(프로토콜 판)를 기록하고, 판이 처음 드러날 때 한 줄 남긴다.
    ///
    /// 이 값으로 프레임 크기를 고른다 — 구버전 폰(≤ v1.0.2)은 1600바이트가 넘는 프레임을
    /// `frame length out of range` 로 거부하며 링크를 끊어 버리기 때문이다.
    fn note_peer_version(&self, f: &Frame) {
        let Some(&ver) = f.payload.first() else { return };
        let prev = self.stats.peer_ver.swap(ver, Ordering::Relaxed);
        if prev != ver {
            self.log.line(&format!(
                "상대 프로토콜 v{ver} — {}",
                if ver >= frame::PROTO_VER {
                    "32KB 프레임"
                } else {
                    "1.4KB 프레임(구버전 호환)"
                }
            ));
        }
    }

    /// 지금 상대에게 쓸 프레임 크기(단위 바이트).
    pub fn chunk_size(&self) -> usize {
        chunk_for(&self.stats)
    }

    fn contains(&self, id: u32) -> bool {
        self.sessions.lock().map(|s| s.contains_key(&id)).unwrap_or(false)
    }

    fn insert(&self, id: u32, sess: Sess) {
        if let Ok(mut map) = self.sessions.lock() {
            map.insert(id, sess);
            self.stats.conns.store(map.len() as i32, Ordering::Relaxed);
        }
    }

    fn remove_session(&self, id: u32) {
        if let Ok(mut map) = self.sessions.lock() {
            map.remove(&id);
            self.stats.conns.store(map.len() as i32, Ordering::Relaxed);
        }
    }

    fn with_tcp(&self, id: u32, f: impl FnOnce(&mpsc::Sender<TcpCmd>)) {
        if let Ok(map) = self.sessions.lock() {
            if let Some(Sess::Tcp { tx }) = map.get(&id) {
                f(tx);
            }
        }
    }

    fn with_udp(&self, id: u32, f: impl FnOnce(&mpsc::Sender<Vec<u8>>)) {
        if let Ok(map) = self.sessions.lock() {
            if let Some(Sess::Udp { tx }) = map.get(&id) {
                f(tx);
            }
        }
    }

    fn spawn_tcp(&self, id: u32, dst: [u8; 4], port: u16) {
        let link = self.link.clone();
        let sessions = self.sessions.clone();
        let log = self.log.clone();
        let stats = self.stats.clone();
        let timeout = self.cfg.connect_timeout;
        let (tx, rx) = mpsc::channel::<TcpCmd>();
        self.insert(id, Sess::Tcp { tx });

        let target = SocketAddrV4::new(Ipv4Addr::from(dst), port);
        std::thread::spawn(move || {
            let stream = match TcpStream::connect_timeout(&SocketAddr::V4(target), timeout) {
                Ok(s) => s,
                Err(e) => {
                    let kind = e.kind();
                    let code = match kind {
                        std::io::ErrorKind::ConnectionRefused => frame::FAIL_REFUSED,
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => frame::FAIL_TIMEOUT,
                        _ => frame::FAIL_ERROR,
                    };
                    log.line(&format!("{}:{} 연결 실패 — {}", fmt_ip(dst), port, e));
                    let _ = link.send(msg::TCP_OPEN_FAIL, id, &[code]);
                    stats.failed.fetch_add(1, Ordering::Relaxed);
                    if let Ok(mut map) = sessions.lock() {
                        map.remove(&id);
                        stats.conns.store(map.len() as i32, Ordering::Relaxed);
                    }
                    return;
                }
            };
            let _ = stream.set_nodelay(true);
            let _ = link.send(msg::TCP_OPEN_OK, id, &[]);
            stats.tcp_open.fetch_add(1, Ordering::Relaxed);
            log.line(&format!("{}:{} 중계 시작 (세션 {})", fmt_ip(dst), port, id));

            let reader = match stream.try_clone() {
                Ok(r) => r,
                Err(e) => {
                    log.line(&format!("소켓 복제 실패: {e}"));
                    let _ = link.send(msg::TCP_CLOSE, id, &[frame::CLOSE_ERROR]);
                    if let Ok(mut map) = sessions.lock() {
                        map.remove(&id);
                    }
                    return;
                }
            };

            let l2 = link.clone();
            let s2 = sessions.clone();
            let st2 = stats.clone();
            let reader_thread = std::thread::spawn(move || {
                let mut buf = vec![0u8; 64 * 1024];
                let mut reader = reader;
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            // 한 프레임이 상대가 받을 수 있는 크기를 넘지 않게 나눠 보낸다.
                            // (줄이면 프레임·잠금·flush 횟수가 늘어 전체 속도가 떨어진다)
                            let chunk = chunk_for(&st2);
                            for part in buf[..n].chunks(chunk) {
                                if l2.send(msg::TCP_DATA, id, part).is_err() {
                                    return;
                                }
                            }
                        }
                        Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
                let _ = l2.send(msg::TCP_CLOSE, id, &[frame::CLOSE_FIN]);
                if let Ok(mut map) = s2.lock() {
                    map.remove(&id);
                    st2.conns.store(map.len() as i32, Ordering::Relaxed);
                }
            });

            let mut stream = stream;
            while let Ok(cmd) = rx.recv() {
                match cmd {
                    TcpCmd::Data(data) => {
                        if stream.write_all(&data).is_err() {
                            break;
                        }
                    }
                    TcpCmd::Close => break,
                }
            }
            let _ = stream.shutdown(Shutdown::Both);
            let _ = reader_thread.join();
            if let Ok(mut map) = sessions.lock() {
                map.remove(&id);
                stats.conns.store(map.len() as i32, Ordering::Relaxed);
            }
        });
    }

    fn spawn_udp(&self, id: u32, dst: [u8; 4], port: u16) {
        let socket = match UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)) {
            Ok(s) => s,
            Err(e) => {
                self.log.line(&format!("UDP 소켓 생성 실패: {e}"));
                return;
            }
        };
        let target = SocketAddrV4::new(Ipv4Addr::from(dst), port);
        if let Err(e) = socket.connect(target) {
            self.log.line(&format!("UDP {}:{} 연결 실패 — {}", fmt_ip(dst), port, e));
            return;
        }
        let _ = socket.set_read_timeout(Some(Duration::from_millis(300)));

        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        self.insert(id, Sess::Udp { tx });

        let writer = match socket.try_clone() {
            Ok(s) => s,
            Err(e) => {
                self.log.line(&format!("UDP 소켓 복제 실패: {e}"));
                return;
            }
        };
        std::thread::spawn(move || {
            for data in rx {
                if writer.send(&data).is_err() {
                    break;
                }
            }
        });

        let link = self.link.clone();
        let sessions = self.sessions.clone();
        let stats = self.stats.clone();
        let log = self.log.clone();
        let idle = self.cfg.udp_idle;
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 64 * 1024];
            let mut last = Instant::now();
            loop {
                match socket.recv(&mut buf) {
                    Ok(n) => {
                        last = Instant::now();
                        if n > crate::frame::MAX_PAYLOAD {
                            // TUN MTU 를 넘는 데이터그램은 받는 폰에 넣을 수 없다.
                            log.line(&format!("UDP {}:{} — {}바이트 데이터그램이 너무 커서 버립니다", fmt_ip(dst), port, n));
                            continue;
                        }
                        if link.send(msg::UDP_DGRAM, id, &buf[..n]).is_err() {
                            break;
                        }
                    }
                    Err(ref e)
                        if e.kind() == std::io::ErrorKind::WouldBlock
                            || e.kind() == std::io::ErrorKind::TimedOut =>
                    {
                        if last.elapsed() > idle {
                            break;
                        }
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        log.line(&format!("UDP {}:{} 수신 실패 — {}", fmt_ip(dst), port, e));
                        break;
                    }
                }
            }
            if let Ok(mut map) = sessions.lock() {
                map.remove(&id);
                stats.conns.store(map.len() as i32, Ordering::Relaxed);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_size_follows_peer_protocol_version() {
        let stats = Stats::new();
        // 아직 상대 판을 모르면 구버전으로 본다(1600바이트 프레임이 안전).
        assert_eq!(chunk_for(&stats), LEGACY_CHUNK);
        stats.peer_ver.store(1, Ordering::Relaxed);
        assert_eq!(chunk_for(&stats), LEGACY_CHUNK);
        // 프로토콜 2 상대에게는 32KB 프레임.
        stats.peer_ver.store(frame::PROTO_VER, Ordering::Relaxed);
        assert_eq!(chunk_for(&stats), MAX_CHUNK);
        assert_eq!(MAX_CHUNK, 32 * 1024);
        // 프레임 상한 안에 들어간다(길이 필드 u16).
        assert!(MAX_CHUNK <= frame::MAX_PAYLOAD);
        assert!(frame::MAX_PAYLOAD <= u16::MAX as usize);
    }
}
