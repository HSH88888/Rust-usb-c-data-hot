//! 실제 루프백 서버–클라이언트 중계 테스트.
//!
//! ```text
//!  [테스트의 앱] --IP패킷--> [Client(TUN 스택)] --프레임--> [Server(중계)] --> [진짜 TCP/UDP 서버]
//! ```
//!
//! USB 케이블 자리에 `UnixStream` 한 쌍을 넣어 바이트 스트림만 바꿔 끼운다.

use std::io::{Read, Write};
use std::net::{TcpListener, UdpSocket};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use usbnet::client::{Client, ClientConfig, TunSink};
use usbnet::frame::{msg, Frame, FrameReader};
use usbnet::ipv4::{self, PROTO_ICMP, PROTO_TCP, PROTO_UDP};
use usbnet::linkio::LinkWriter;
use usbnet::log::MemoryLog;
use usbnet::server::{Server, ServerConfig};
use usbnet::stats::Stats;
use usbnet::{tcpseg, udpseg};

const TUN_IP: [u8; 4] = [10, 66, 0, 2];

struct ChannelTun {
    tx: Sender<Vec<u8>>,
}

impl TunSink for ChannelTun {
    fn write_packet(&self, pkt: &[u8]) -> std::io::Result<()> {
        self.tx
            .send(pkt.to_vec())
            .map(|_| ())
            .map_err(|_| std::io::Error::other("tun channel closed"))
    }
}

struct Harness {
    client: Arc<Client>,
    #[allow(dead_code)]
    server: Arc<Server>,
    tun_in: Sender<Vec<u8>>,
    tun_out: Receiver<Vec<u8>>,
    log: Arc<MemoryLog>,
    client_stats: Arc<Stats>,
    server_stats: Arc<Stats>,
    stop: Arc<AtomicBool>,
    client_end: UnixStream,
    server_end: UnixStream,
}

impl Harness {
    fn new() -> Harness {
        let (client_end, server_end) = UnixStream::pair().expect("socketpair");
        let stats_c = Arc::new(Stats::new());
        let stats_s = Arc::new(Stats::new());
        let log = Arc::new(MemoryLog::new());

        let client_writer = Arc::new(LinkWriter::new(
            Box::new(client_end.try_clone().expect("clone")),
            stats_c.clone(),
        ));
        let server_writer = Arc::new(LinkWriter::new(
            Box::new(server_end.try_clone().expect("clone")),
            stats_s.clone(),
        ));

        let (tun_in_tx, tun_in_rx) = mpsc::channel::<Vec<u8>>();
        let (tun_out_tx, tun_out_rx) = mpsc::channel::<Vec<u8>>();

        let client = Arc::new(Client::new(
            ClientConfig::default(),
            Arc::new(ChannelTun { tx: tun_out_tx }),
            client_writer,
            stats_c.clone(),
            log.clone(),
        ));
        let server = Arc::new(Server::new(
            server_writer,
            stats_s.clone(),
            log.clone(),
            ServerConfig {
                connect_timeout: Duration::from_secs(3),
                udp_idle: Duration::from_secs(5),
            },
        ));
        let stop = Arc::new(AtomicBool::new(false));

        // 링크 수신 스레드
        {
            let c = client.clone();
            let mut reader = FrameReader::new(client_end.try_clone().expect("clone"));
            let stop = stop.clone();
            thread::spawn(move || loop {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                match reader.read_frame() {
                    Ok(Some(f)) => c.on_frame(&f),
                    Ok(None) => return,
                    Err(_) => return,
                }
            });
        }
        {
            let s = server.clone();
            let mut reader = FrameReader::new(server_end.try_clone().expect("clone"));
            let stop = stop.clone();
            thread::spawn(move || loop {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                match reader.read_frame() {
                    Ok(Some(f)) => s.on_frame(&f),
                    Ok(None) => return,
                    Err(_) => return,
                }
            });
        }
        // TUN 입력 스레드
        {
            let c = client.clone();
            thread::spawn(move || {
                for pkt in tun_in_rx {
                    c.on_tun_packet(&pkt);
                }
            });
        }
        // 주기 작업
        {
            let c = client.clone();
            let s = server.clone();
            let stop = stop.clone();
            thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(100));
                    c.tick();
                    s.tick();
                }
            });
        }

        client.hello();
        server.hello();

        Harness {
            client,
            server,
            tun_in: tun_in_tx,
            tun_out: tun_out_rx,
            log,
            client_stats: stats_c,
            server_stats: stats_s,
            stop,
            client_end,
            server_end,
        }
    }

    fn flow_count(&self) -> usize {
        self.client.flow_count()
    }

    fn send_packet(&self, pkt: Vec<u8>) {
        self.tun_in.send(pkt).expect("tun send");
    }

    /// 앱 방향으로 내려온 TCP 세그먼트를 기다린다.
    fn wait_tcp(&self, local_port: u16, remote_port: u16) -> Seg {
        let deadline = Duration::from_secs(8);
        loop {
            let pkt = self
                .tun_out
                .recv_timeout(deadline)
                .unwrap_or_else(|_| panic!("no packet (log: {})", self.log.joined()));
            let Some(ip) = ipv4::parse(&pkt) else { continue };
            if ip.hdr.proto != PROTO_TCP {
                continue;
            }
            let Some(seg) = tcpseg::parse(ip.payload) else { continue };
            if seg.dst_port == local_port && seg.src_port == remote_port {
                assert!(tcpseg::verify(ip.hdr.src, ip.hdr.dst, ip.payload), "bad tcp checksum");
                return Seg {
                    seq: seg.seq,
                    ack: seg.ack,
                    flags: seg.flags,
                    payload: seg.payload.to_vec(),
                };
            }
        }
    }

    fn wait_udp(&self, local_port: u16) -> Vec<u8> {
        let deadline = Duration::from_secs(8);
        loop {
            let pkt = self.tun_out.recv_timeout(deadline).expect("no udp reply");
            let Some(ip) = ipv4::parse(&pkt) else { continue };
            if ip.hdr.proto != PROTO_UDP {
                continue;
            }
            let Some(dg) = udpseg::parse(ip.payload) else { continue };
            if dg.dst_port == local_port {
                assert!(udpseg::verify(ip.hdr.src, ip.hdr.dst, ip.payload), "bad udp checksum");
                return dg.payload.to_vec();
            }
        }
    }

    fn wait_icmp(&self) -> Vec<u8> {
        let deadline = Duration::from_secs(8);
        loop {
            let pkt = self.tun_out.recv_timeout(deadline).expect("no icmp reply");
            let Some(ip) = ipv4::parse(&pkt) else { continue };
            if ip.hdr.proto == PROTO_ICMP {
                return ip.payload.to_vec();
            }
        }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.client_end.shutdown(std::net::Shutdown::Both);
        let _ = self.server_end.shutdown(std::net::Shutdown::Both);
    }
}

#[derive(Debug)]
struct Seg {
    seq: u32,
    ack: u32,
    flags: u8,
    payload: Vec<u8>,
}

/// 테스트 쪽의 아주 작은 TCP 클라이언트(앱이 보내는 패킷을 손으로 만든다).
struct AppTcp {
    local_port: u16,
    remote: [u8; 4],
    remote_port: u16,
    seq: u32,
    ack: u32,
    ip_id: u16,
}

impl AppTcp {
    fn new(local_port: u16, remote: [u8; 4], remote_port: u16) -> Self {
        AppTcp {
            local_port,
            remote,
            remote_port,
            seq: 1000,
            ack: 0,
            ip_id: 1,
        }
    }

    fn packet(&mut self, flags: u8, payload: &[u8]) -> Vec<u8> {
        self.ip_id = self.ip_id.wrapping_add(1);
        let mut seg = Vec::new();
        tcpseg::build(
            TUN_IP,
            self.remote,
            self.local_port,
            self.remote_port,
            self.seq,
            self.ack,
            flags,
            65535,
            payload,
            &mut seg,
        );
        let mut pkt = Vec::new();
        ipv4::build(TUN_IP, self.remote, PROTO_TCP, 64, self.ip_id, &seg, &mut pkt);
        pkt
    }
}

fn tcp_echo_server() -> (u16, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let handle = thread::spawn(move || {
        for conn in listener.incoming() {
            let mut stream = match conn {
                Ok(s) => s,
                Err(_) => continue,
            };
            thread::spawn(move || {
                let mut buf = [0u8; 4096];
                loop {
                    match stream.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            if stream.write_all(&buf[..n]).is_err() {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
            });
        }
    });
    (port, handle)
}

#[test]
fn tcp_through_tunnel_echoes() {
    let (port, _srv) = tcp_echo_server();
    let h = Harness::new();
    let mut app = AppTcp::new(41000, [127, 0, 0, 1], port);
    app.seq = 5000;

    // SYN
    h.send_packet(app.packet(tcpseg::SYN, &[]));
    let synack = h.wait_tcp(app.local_port, app.remote_port);
    assert_eq!(synack.flags & (tcpseg::SYN | tcpseg::ACK), tcpseg::SYN | tcpseg::ACK);
    assert_eq!(synack.ack, app.seq + 1, "SYN-ACK 은 앱의 SYN 을 확인해야 한다");
    app.ack = synack.seq.wrapping_add(1);

    // ACK
    app.seq = app.seq.wrapping_add(1);
    h.send_packet(app.packet(tcpseg::ACK, &[]));

    // 데이터
    let payload = b"hello usb tunnel";
    h.send_packet(app.packet(tcpseg::ACK | tcpseg::PSH, payload));
    app.seq = app.seq.wrapping_add(payload.len() as u32);

    let mut got = Vec::new();
    while got.len() < payload.len() {
        let seg = h.wait_tcp(app.local_port, app.remote_port);
        got.extend_from_slice(&seg.payload);
        app.ack = seg.seq.wrapping_add(seg.payload.len() as u32);
    }
    assert_eq!(&got, payload, "에코 데이터가 그대로 돌아와야 한다");

    // FIN — 앱이 닫으면 상대 쪽 FIN 도 앱으로 와야 한다(그 전에 순수 ACK 이 올 수 있다).
    h.send_packet(app.packet(tcpseg::FIN | tcpseg::ACK, &[]));
    let mut saw_fin = false;
    for _ in 0..4 {
        let seg = h.wait_tcp(app.local_port, app.remote_port);
        if seg.flags & tcpseg::FIN != 0 {
            saw_fin = true;
            break;
        }
    }
    assert!(saw_fin, "상대 FIN 이 앱으로 전달되어야 한다 (log: {})", h.log.joined());
    assert!(h.flow_count() <= 1);
}

#[test]
fn tcp_bulk_transfer_is_not_truncated() {
    // 서버 중계가 한 번에 16KB 씩 읽어도 프레임 상한에 잘리지 않아야 한다.
    let (port, _srv) = tcp_echo_server();
    let h = Harness::new();
    let mut app = AppTcp::new(41002, [127, 0, 0, 1], port);
    app.seq = 70_000;

    h.send_packet(app.packet(tcpseg::SYN, &[]));
    let synack = h.wait_tcp(app.local_port, app.remote_port);
    app.ack = synack.seq.wrapping_add(1);
    app.seq = app.seq.wrapping_add(1);
    h.send_packet(app.packet(tcpseg::ACK, &[]));

    // 40KB 를 MSS(1460) 이하로 나눠 보낸다.
    let payload: Vec<u8> = (0..40_000u32).map(|i| (i % 251) as u8).collect();
    for chunk in payload.chunks(1400) {
        h.send_packet(app.packet(tcpseg::ACK | tcpseg::PSH, chunk));
        app.seq = app.seq.wrapping_add(chunk.len() as u32);
    }

    let mut got = Vec::new();
    let mut guard = 0;
    while got.len() < payload.len() && guard < 500 {
        guard += 1;
        let seg = h.wait_tcp(app.local_port, app.remote_port);
        got.extend_from_slice(&seg.payload);
        app.ack = seg.seq.wrapping_add(seg.payload.len() as u32);
    }
    assert_eq!(got.len(), payload.len(), "40KB 가 그대로 돌아와야 한다 (log: {})", h.log.joined());
    assert_eq!(got, payload);
}

#[test]
fn tcp_connect_failure_sends_rst() {
    // 아무도 듣지 않는 포트
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    drop(listener);

    let h = Harness::new();
    let mut app = AppTcp::new(41001, [127, 0, 0, 1], port);
    h.send_packet(app.packet(tcpseg::SYN, &[]));
    let synack = h.wait_tcp(app.local_port, app.remote_port);
    app.ack = synack.seq.wrapping_add(1);

    let rst = h.wait_tcp(app.local_port, app.remote_port);
    assert!(rst.flags & tcpseg::RST != 0, "연결 실패는 RST 로 앱에 알린다 (log: {})", h.log.joined());
}

#[test]
fn udp_through_tunnel_roundtrip() {
    let sock = UdpSocket::bind("127.0.0.1:0").expect("bind udp");
    let port = sock.local_addr().expect("addr").port();
    thread::spawn(move || {
        let mut buf = [0u8; 2048];
        loop {
            let Ok((n, from)) = sock.recv_from(&mut buf) else { return };
            let _ = sock.send_to(&buf[..n], from);
        }
    });

    let h = Harness::new();
    let local_port = 5353u16;
    let mut dg = Vec::new();
    udpseg::build(TUN_IP, [127, 0, 0, 1], local_port, port, b"dns-ish-question", &mut dg);
    let mut pkt = Vec::new();
    ipv4::build(TUN_IP, [127, 0, 0, 1], PROTO_UDP, 64, 9, &dg, &mut pkt);
    h.send_packet(pkt);

    assert_eq!(h.wait_udp(local_port), b"dns-ish-question");
}

#[test]
fn icmp_echo_is_answered_locally() {
    let h = Harness::new();
    // 앱이 gateway 로 ping 을 보낸 상황.
    let mut icmp = vec![8, 0, 0, 0, 0x12, 0x34, 0, 1];
    icmp.extend_from_slice(b"ping-data");
    let sum = ipv4::checksum(&icmp);
    icmp[2] = (sum >> 8) as u8;
    icmp[3] = sum as u8;
    let mut pkt = Vec::new();
    ipv4::build(TUN_IP, [8, 8, 8, 8], PROTO_ICMP, 64, 3, &icmp, &mut pkt);
    h.send_packet(pkt);

    let reply = h.wait_icmp();
    assert_eq!(reply[0], 0, "Echo Reply 여야 한다");
    assert_eq!(&reply[8..], b"ping-data");
    assert_eq!(ipv4::checksum(&reply), 0);
}

#[test]
fn hello_sets_peer_role_on_both_sides() {
    let h = Harness::new();
    let mut ok = false;
    for _ in 0..100 {
        thread::sleep(Duration::from_millis(20));
        let c = h.client_stats.snapshot();
        let s = h.server_stats.snapshot();
        if c.peer_role == usbnet::frame::ROLE_SERVER
            && s.peer_role == usbnet::frame::ROLE_CLIENT
        {
            ok = true;
            break;
        }
    }
    assert!(ok, "서로의 역할을 알아야 한다 (log: {})", h.log.joined());
}

#[test]
fn hello_agrees_on_frame_protocol() {
    // 양쪽이 프레임 형식 판을 주고받아야 서버가 32KB 프레임을 쓸지 정할 수 있다.
    let h = Harness::new();
    let want = usbnet::frame::PROTO_VER;
    let mut ok = false;
    for _ in 0..100 {
        thread::sleep(Duration::from_millis(20));
        if h.client_stats.snapshot().peer_ver == want
            && h.server_stats.snapshot().peer_ver == want
        {
            ok = true;
            break;
        }
    }
    assert!(
        ok,
        "서로의 프로토콜 판(v{want})을 알아야 한다 (log: {})",
        h.log.joined()
    );
}

#[test]
fn frames_survive_byte_stream() {
    // 프레이밍이 실제 스트림에서 여러 프레임을 순서대로 복원하는지.
    let (mut w, b) = UnixStream::pair().expect("pair");
    let mut r = FrameReader::new(b.try_clone().expect("clone"));
    let mut bytes = Vec::new();
    for i in 0..5u32 {
        let mut f = Frame::new(msg::TCP_DATA, i, format!("payload-{i}").as_bytes());
        f.flags = i as u8;
        let mut one = Vec::new();
        f.encode(&mut one);
        bytes.extend_from_slice(&one);
    }
    // 한 번에 다 쓰기 + 조각내어 쓰기를 섞는다.
    w.write_all(&bytes[..10]).expect("write");
    w.write_all(&bytes[10..]).expect("write");
    for i in 0..5u32 {
        let f = r.read_frame().expect("read").expect("frame");
        assert_eq!(f.session, i);
        assert_eq!(f.payload, format!("payload-{i}").into_bytes());
    }
    drop(w);
    assert!(r.read_frame().expect("eof").is_none());
}
