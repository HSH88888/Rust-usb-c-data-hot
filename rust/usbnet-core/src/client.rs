//! 인터넷을 **받는** 폰: `VpnService` 의 TUN 패킷 ↔ 경량 사용자 공간 TCP/UDP 스택 ↔ USB 프레임.
//!
//! 앱들이 TUN 으로 내보내는 IP 패킷을 받아
//!
//! * TCP: SYN 에 SYN+ACK 로 직접 답하고(폰 입장에서 상대 서버인 척), 앱이 보낸 데이터를
//!   `MSG_TCP_DATA` 로 USB 너머 서버에 넘긴다. 서버가 돌려준 데이터는 알맞은 순번으로
//!   다시 TCP 세그먼트로 만들어 TUN 에 써 준다.
//! * UDP: 로컬 포트+목적지 단위로 NAT 표를 만들어 `MSG_UDP_OPEN`/`MSG_UDP_DGRAM` 으로 중계한다.
//! * ICMP Echo 요청: 터널이 살아 있음을 알리도록 로컬에서 Echo 응답을 만든다.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::frame::{self, msg, Frame};
use crate::icmpv4;
use crate::ipv4::{self, PROTO_ICMP, PROTO_TCP, PROTO_UDP};
use crate::linkio::LinkWriter;
use crate::log::Log;
use crate::stats::{Stats, LINK_ERROR};
use crate::tcpseg;
use crate::udpseg;
use crate::util::{fmt_ip, Rng};

/// TUN 으로 IP 패킷을 내려보내는 쪽(안드로이드에서는 fd 쓰기).
pub trait TunSink: Send + Sync {
    fn write_packet(&self, pkt: &[u8]) -> std::io::Result<()>;
}

#[derive(Clone, Copy, Debug)]
pub struct ClientConfig {
    pub tun_ip: [u8; 4],
    pub mtu: usize,
}

impl Default for ClientConfig {
    fn default() -> Self {
        ClientConfig {
            tun_ip: crate::TUN_IP,
            mtu: crate::MTU,
        }
    }
}

impl ClientConfig {
    fn mss(&self) -> usize {
        self.mtu.saturating_sub(40).max(536)
    }
}

const PENDING_LIMIT: usize = 128 * 1024;
const OPEN_TIMEOUT: Duration = Duration::from_secs(8);
const UDP_IDLE: Duration = Duration::from_secs(180);
const CLOSE_LINGER: Duration = Duration::from_secs(5);

pub struct TcpFlow {
    session: u32,
    local: [u8; 4],
    local_port: u16,
    remote: [u8; 4],
    remote_port: u16,
    rcv_nxt: u32,
    snd_nxt: u32,
    open_ok: bool,
    open_at: Instant,
    pending: VecDeque<Vec<u8>>,
    pending_bytes: usize,
    app_fin: bool,
    remote_fin: bool,
    closed_at: Option<Instant>,
    last: Instant,
}

impl TcpFlow {
    fn pending_push(&mut self, data: &[u8]) {
        if self.pending_bytes + data.len() > PENDING_LIMIT {
            return;
        }
        self.pending_bytes += data.len();
        self.pending.push_back(data.to_vec());
    }

    fn take_pending(&mut self) -> Vec<Vec<u8>> {
        self.pending_bytes = 0;
        self.pending.drain(..).collect()
    }

    fn view(&self) -> FlowView {
        FlowView {
            local: self.local,
            local_port: self.local_port,
            remote: self.remote,
            remote_port: self.remote_port,
        }
    }
}

struct UdpFlow {
    session: u32,
    local: [u8; 4],
    local_port: u16,
    remote: [u8; 4],
    remote_port: u16,
    last: Instant,
}

#[derive(Clone, Copy)]
struct FlowView {
    local: [u8; 4],
    local_port: u16,
    remote: [u8; 4],
    remote_port: u16,
}

struct State {
    tcp: HashMap<u16, TcpFlow>,
    tcp_session: HashMap<u32, u16>,
    udp: HashMap<u32, UdpFlow>,
    udp_key: HashMap<(u16, [u8; 4], u16), u32>,
    next_session: u32,
    rng: Rng,
    ip_id: u16,
    last_ping: Instant,
}

pub struct Client {
    inner: Mutex<State>,
    tun: Arc<dyn TunSink>,
    link: Arc<LinkWriter>,
    stats: Arc<Stats>,
    log: Arc<dyn Log>,
    cfg: ClientConfig,
}

impl Client {
    pub fn new(
        cfg: ClientConfig,
        tun: Arc<dyn TunSink>,
        link: Arc<LinkWriter>,
        stats: Arc<Stats>,
        log: Arc<dyn Log>,
    ) -> Self {
        Client {
            inner: Mutex::new(State {
                tcp: HashMap::new(),
                tcp_session: HashMap::new(),
                udp: HashMap::new(),
                udp_key: HashMap::new(),
                next_session: 1,
                rng: Rng::seeded(),
                ip_id: 1,
                last_ping: Instant::now(),
            }),
            tun,
            link,
            stats,
            log,
            cfg,
        }
    }

    /// USB 가 붙었음을 알린다(인사 프레임 전송).
    pub fn hello(&self) {
        let _ = self
            .link
            .send(msg::HELLO, 0, &frame::hello_payload(frame::ROLE_CLIENT));
    }

    /// TUN 에서 읽은 IP 패킷 하나를 처리한다.
    pub fn on_tun_packet(&self, pkt: &[u8]) {
        let mut out_p = Vec::new();
        let mut out_f = Vec::new();
        {
            let Ok(mut st) = self.inner.lock() else { return };
            handle_tun(&mut st, &self.cfg, self.log.as_ref(), &self.stats, pkt, &mut out_p, &mut out_f);
        }
        self.flush(out_p, out_f);
    }

    /// USB 에서 받은 프레임 하나를 처리한다.
    pub fn on_frame(&self, f: &Frame) {
        let mut out_p = Vec::new();
        let mut out_f = Vec::new();
        {
            let Ok(mut st) = self.inner.lock() else { return };
            handle_frame(&mut st, &self.cfg, self.log.as_ref(), &self.stats, f, &mut out_p, &mut out_f);
        }
        self.flush(out_p, out_f);
    }

    /// 1초에 한 번: 멈춘 흐름 정리, 5초마다 PING.
    pub fn tick(&self) {
        let mut out_p = Vec::new();
        let mut out_f = Vec::new();
        {
            let Ok(mut st) = self.inner.lock() else { return };
            let now = Instant::now();

            let mut expired = Vec::new();
            let mut finished = Vec::new();
            for (&port, flow) in st.tcp.iter() {
                if !flow.open_ok && now.duration_since(flow.open_at) > OPEN_TIMEOUT {
                    expired.push(port);
                } else if flow.remote_fin && flow.app_fin {
                    finished.push(port);
                } else if let Some(t) = flow.closed_at {
                    if now.duration_since(t) > CLOSE_LINGER {
                        finished.push(port);
                    }
                }
            }
            for port in expired {
                if let Some(flow) = st.tcp.remove(&port) {
                    st.tcp_session.remove(&flow.session);
                    self.log.line(&format!(
                        "{}:{} 응답 없음 — 연결을 닫습니다",
                        fmt_ip(flow.remote),
                        flow.remote_port
                    ));
                    emit_segment(&mut st.ip_id, &flow.view(), flow.snd_nxt, flow.rcv_nxt, tcpseg::RST | tcpseg::ACK, &[], &mut out_p);
                }
            }
            for port in finished {
                if let Some(flow) = st.tcp.remove(&port) {
                    st.tcp_session.remove(&flow.session);
                }
            }

            let stale: Vec<u32> = st
                .udp
                .values()
                .filter(|f| now.duration_since(f.last) > UDP_IDLE)
                .map(|f| f.session)
                .collect();
            for s in stale {
                if let Some(f) = st.udp.remove(&s) {
                    st.udp_key.remove(&(f.local_port, f.remote, f.remote_port));
                }
            }

            self.stats
                .conns
                .store((st.tcp.len() + st.udp.len()) as i32, Ordering::Relaxed);

            if now.duration_since(st.last_ping) >= Duration::from_secs(5) {
                st.last_ping = now;
                out_f.push(Frame::new(msg::PING, 0, &frame::ping_payload(crate::util::now_ms())));
            }
        }
        self.flush(out_p, out_f);
    }

    pub fn flow_count(&self) -> usize {
        self.inner
            .lock()
            .map(|st| st.tcp.len() + st.udp.len())
            .unwrap_or(0)
    }

    fn flush(&self, pkts: Vec<Vec<u8>>, frames: Vec<Frame>) {
        for pkt in pkts {
            match self.tun.write_packet(&pkt) {
                Ok(()) => {
                    self.stats.tun_tx_pkts.fetch_add(1, Ordering::Relaxed);
                }
                Err(e) => {
                    self.log.line(&format!("TUN 쓰기 실패: {e}"));
                    self.stats.link.store(LINK_ERROR, Ordering::Relaxed);
                    return;
                }
            }
        }
        for f in frames {
            if let Err(e) = self.link.send_frame(&f) {
                self.log.line(&format!("USB 쓰기 실패: {e}"));
                self.stats.link.store(LINK_ERROR, Ordering::Relaxed);
                return;
            }
        }
    }
}

// --- 패킷 생성 ------------------------------------------------------------

/// 앱으로 가는 TCP 세그먼트: 출발지가 상대 서버, 목적지가 이 폰의 TUN 주소.
fn emit_segment(
    ip_id: &mut u16,
    flow: &FlowView,
    seq: u32,
    ack: u32,
    flags: u8,
    payload: &[u8],
    out: &mut Vec<Vec<u8>>,
) {
    let mut seg = Vec::with_capacity(20 + payload.len());
    tcpseg::build(
        flow.remote,
        flow.local,
        flow.remote_port,
        flow.local_port,
        seq,
        ack,
        flags,
        65535,
        payload,
        &mut seg,
    );
    let mut pkt = Vec::with_capacity(20 + seg.len());
    *ip_id = ip_id.wrapping_add(1);
    ipv4::build(flow.remote, flow.local, PROTO_TCP, 64, *ip_id, &seg, &mut pkt);
    out.push(pkt);
}

fn emit_syn_ack(cfg: &ClientConfig, ip_id: &mut u16, flow: &FlowView, isn: u32, ack: u32, out: &mut Vec<Vec<u8>>) {
    let mut seg = Vec::with_capacity(24);
    tcpseg::build_syn_mss(
        flow.remote,
        flow.local,
        flow.remote_port,
        flow.local_port,
        isn,
        ack,
        tcpseg::SYN | tcpseg::ACK,
        65535,
        cfg.mss() as u16,
        &mut seg,
    );
    let mut pkt = Vec::with_capacity(44);
    *ip_id = ip_id.wrapping_add(1);
    ipv4::build(flow.remote, flow.local, PROTO_TCP, 64, *ip_id, &seg, &mut pkt);
    out.push(pkt);
}

// --- TUN → USB ------------------------------------------------------------

fn handle_tun(
    st: &mut State,
    cfg: &ClientConfig,
    log: &dyn Log,
    stats: &Stats,
    pkt: &[u8],
    out_p: &mut Vec<Vec<u8>>,
    out_f: &mut Vec<Frame>,
) {
    let Some(ip) = ipv4::parse(pkt) else { return };
    if !ipv4::verify_header_checksum(pkt) {
        log.line("IPv4 체크섬 오류 패킷 — 버림");
        return;
    }
    // TUN 에서 올라오는 패킷은 앱이 보낸 것: 출발지가 우리 TUN 주소다.
    if ip.hdr.src != cfg.tun_ip {
        return;
    }
    stats.tun_rx_pkts.fetch_add(1, Ordering::Relaxed);
    match ip.hdr.proto {
        PROTO_TCP => handle_tcp(st, cfg, log, stats, ip.hdr.dst, ip.payload, out_p, out_f),
        PROTO_UDP => handle_udp(st, cfg, log, stats, ip.hdr.dst, ip.payload, out_f),
        PROTO_ICMP => {
            if icmpv4::is_echo_request(ip.payload) {
                // ping 은 어느 주소로 보내든 그 주소에서 온 것처럼 응답한다.
                let reply = icmpv4::echo_reply(ip.payload);
                let mut p = Vec::new();
                st.ip_id = st.ip_id.wrapping_add(1);
                ipv4::build(ip.hdr.dst, cfg.tun_ip, PROTO_ICMP, 64, st.ip_id, &reply, &mut p);
                out_p.push(p);
            }
        }
        _ => {}
    }
}

fn alloc_session(st: &mut State) -> u32 {
    let s = st.next_session;
    st.next_session = st.next_session.wrapping_add(1).max(1);
    s
}

/// 앱이 보낸 세그먼트가 기대 순번보다 얼마나 뒤인지(재전송이면 건너뛸 바이트 수).
fn seq_offset(seq: u32, rcv_nxt: u32) -> Option<usize> {
    let d = rcv_nxt.wrapping_sub(seq);
    if d == 0 {
        Some(0)
    } else if d < 0x8000_0000 {
        Some(d as usize)
    } else {
        None
    }
}

fn handle_tcp(
    st: &mut State,
    cfg: &ClientConfig,
    log: &dyn Log,
    stats: &Stats,
    src: [u8; 4],
    payload: &[u8],
    out_p: &mut Vec<Vec<u8>>,
    out_f: &mut Vec<Frame>,
) {
    let Some(seg) = tcpseg::parse(payload) else { return };
    if !tcpseg::verify(src, cfg.tun_ip, payload) {
        log.line("TCP 체크섬 오류 세그먼트 — 버림");
        return;
    }
    let local_port = seg.src_port;
    let remote_port = seg.dst_port;
    let is_syn = seg.flags & tcpseg::SYN != 0 && seg.flags & tcpseg::ACK == 0;

    if is_syn {
        // 같은 로컬 포트로 새 SYN 이 오면 이전 흐름은 버린다.
        if let Some(old) = st.tcp.remove(&local_port) {
            st.tcp_session.remove(&old.session);
        }
        let session = alloc_session(st);
        let isn = st.rng.next_u32();
        let flow = TcpFlow {
            session,
            local: cfg.tun_ip,
            local_port,
            remote: src,
            remote_port,
            rcv_nxt: seg.seq.wrapping_add(1),
            snd_nxt: isn.wrapping_add(1),
            open_ok: false,
            open_at: Instant::now(),
            pending: VecDeque::new(),
            pending_bytes: 0,
            app_fin: false,
            remote_fin: false,
            closed_at: None,
            last: Instant::now(),
        };
        let view = flow.view();
        emit_syn_ack(cfg, &mut st.ip_id, &view, isn, flow.rcv_nxt, out_p);
        out_f.push(Frame::new(
            msg::TCP_OPEN,
            session,
            &frame::open_payload(src, remote_port),
        ));
        stats.tcp_open.fetch_add(1, Ordering::Relaxed);
        log.line(&format!("연결 요청 {}:{} (세션 {})", fmt_ip(src), remote_port, session));
        st.tcp.insert(local_port, flow);
        st.tcp_session.insert(session, local_port);
        return;
    }

    let Some(mut flow) = st.tcp.remove(&local_port) else {
        // 모르는 세그먼트 — 앱이 연결이 없다고 알도록 RST.
        if seg.flags & tcpseg::RST == 0 {
            let view = FlowView {
                local: cfg.tun_ip,
                local_port,
                remote: src,
                remote_port,
            };
            let ack = seg.seq.wrapping_add(seg.payload.len() as u32);
            emit_segment(&mut st.ip_id, &view, seg.ack, ack, tcpseg::RST | tcpseg::ACK, &[], out_p);
        }
        return;
    };

    if flow.remote != src || flow.remote_port != remote_port {
        st.tcp.insert(local_port, flow);
        return;
    }
    flow.last = Instant::now();

    if seg.flags & tcpseg::RST != 0 {
        st.tcp_session.remove(&flow.session);
        out_f.push(Frame::new(msg::TCP_CLOSE, flow.session, &[frame::CLOSE_RST]));
        return;
    }

    let mut ack_needed = false;
    let len = seg.payload.len();
    if len > 0 {
        match seq_offset(seg.seq, flow.rcv_nxt) {
            Some(skip) if skip < len => {
                let fresh_len = len - skip;
                flow.rcv_nxt = flow.rcv_nxt.wrapping_add(fresh_len as u32);
                if flow.open_ok {
                    let session = flow.session;
                    for chunk in seg.payload[skip..].chunks(cfg.mss()) {
                        out_f.push(Frame::new(msg::TCP_DATA, session, chunk));
                    }
                } else {
                    let data = seg.payload[skip..].to_vec();
                    flow.pending_push(&data);
                }
            }
            _ => {}
        }
        ack_needed = true;
    }

    if seg.flags & tcpseg::FIN != 0 {
        flow.rcv_nxt = flow.rcv_nxt.wrapping_add(1);
        flow.app_fin = true;
        if flow.closed_at.is_none() {
            flow.closed_at = Some(Instant::now());
        }
        out_f.push(Frame::new(msg::TCP_CLOSE, flow.session, &[frame::CLOSE_FIN]));
        ack_needed = true;
    }

    if ack_needed {
        let view = flow.view();
        emit_segment(&mut st.ip_id, &view, flow.snd_nxt, flow.rcv_nxt, tcpseg::ACK, &[], out_p);
    }
    st.tcp.insert(local_port, flow);
}

fn handle_udp(
    st: &mut State,
    cfg: &ClientConfig,
    log: &dyn Log,
    stats: &Stats,
    src: [u8; 4],
    payload: &[u8],
    out_f: &mut Vec<Frame>,
) {
    let Some(dg) = udpseg::parse(payload) else { return };
    if !udpseg::verify(src, cfg.tun_ip, payload) {
        log.line("UDP 체크섬 오류 데이터그램 — 버림");
        return;
    }
    let key = (dg.src_port, src, dg.dst_port);
    let session = match st.udp_key.get(&key).copied() {
        Some(s) => s,
        None => {
            let s = alloc_session(st);
            st.udp.insert(
                s,
                UdpFlow {
                    session: s,
                    local: cfg.tun_ip,
                    local_port: dg.src_port,
                    remote: src,
                    remote_port: dg.dst_port,
                    last: Instant::now(),
                },
            );
            st.udp_key.insert(key, s);
            out_f.push(Frame::new(msg::UDP_OPEN, s, &frame::open_payload(src, dg.dst_port)));
            stats.udp_open.fetch_add(1, Ordering::Relaxed);
            s
        }
    };
    if let Some(flow) = st.udp.get_mut(&session) {
        flow.last = Instant::now();
    }
    out_f.push(Frame::new(msg::UDP_DGRAM, session, dg.payload));
}

// --- USB → TUN ------------------------------------------------------------

fn handle_frame(
    st: &mut State,
    cfg: &ClientConfig,
    log: &dyn Log,
    stats: &Stats,
    f: &Frame,
    out_p: &mut Vec<Vec<u8>>,
    out_f: &mut Vec<Frame>,
) {
    match f.typ {
        msg::TCP_OPEN_OK => {
            let Some(&port) = st.tcp_session.get(&f.session) else { return };
            let pending = match st.tcp.get_mut(&port) {
                Some(flow) => {
                    flow.open_ok = true;
                    flow.take_pending()
                }
                None => return,
            };
            for chunk in pending {
                for part in chunk.chunks(cfg.mss()) {
                    out_f.push(Frame::new(msg::TCP_DATA, f.session, part));
                }
            }
        }
        msg::TCP_OPEN_FAIL => {
            let Some(&port) = st.tcp_session.get(&f.session) else { return };
            if let Some(flow) = st.tcp.remove(&port) {
                st.tcp_session.remove(&f.session);
                log.line(&format!(
                    "상대가 연결하지 못했습니다: {}:{}",
                    fmt_ip(flow.remote),
                    flow.remote_port
                ));
                let view = flow.view();
                emit_segment(&mut st.ip_id, &view, flow.snd_nxt, flow.rcv_nxt, tcpseg::RST | tcpseg::ACK, &[], out_p);
                stats.failed.fetch_add(1, Ordering::Relaxed);
            }
        }
        msg::TCP_DATA => {
            let Some(&port) = st.tcp_session.get(&f.session) else { return };
            let Some(flow) = st.tcp.get(&port) else { return };
            let view = flow.view();
            let mut seq = flow.snd_nxt;
            let ack = flow.rcv_nxt;
            for part in f.payload.chunks(cfg.mss()) {
                emit_segment(&mut st.ip_id, &view, seq, ack, tcpseg::ACK | tcpseg::PSH, part, out_p);
                seq = seq.wrapping_add(part.len() as u32);
            }
            if let Some(flow) = st.tcp.get_mut(&port) {
                flow.snd_nxt = seq;
            }
        }
        msg::TCP_CLOSE => {
            let reason = f.payload.first().copied().unwrap_or(frame::CLOSE_FIN);
            let Some(&port) = st.tcp_session.get(&f.session) else { return };
            let Some(flow) = st.tcp.get(&port) else { return };
            let view = flow.view();
            let seq = flow.snd_nxt;
            let ack = flow.rcv_nxt;
            if reason == frame::CLOSE_RST || reason == frame::CLOSE_ERROR {
                emit_segment(&mut st.ip_id, &view, seq, ack, tcpseg::RST | tcpseg::ACK, &[], out_p);
                st.tcp.remove(&port);
                st.tcp_session.remove(&f.session);
            } else if !flow.remote_fin {
                emit_segment(&mut st.ip_id, &view, seq, ack, tcpseg::FIN | tcpseg::ACK, &[], out_p);
                if let Some(flow) = st.tcp.get_mut(&port) {
                    flow.snd_nxt = seq.wrapping_add(1);
                    flow.remote_fin = true;
                    if flow.closed_at.is_none() {
                        flow.closed_at = Some(Instant::now());
                    }
                }
            }
        }
        msg::UDP_DGRAM => {
            let Some(flow) = st.udp.get(&f.session) else { return };
            let view = FlowView {
                local: flow.local,
                local_port: flow.local_port,
                remote: flow.remote,
                remote_port: flow.remote_port,
            };
            let mut dg = Vec::with_capacity(8 + f.payload.len());
            udpseg::build(view.remote, view.local, view.remote_port, view.local_port, &f.payload, &mut dg);
            let mut pkt = Vec::with_capacity(20 + dg.len());
            st.ip_id = st.ip_id.wrapping_add(1);
            ipv4::build(view.remote, view.local, PROTO_UDP, 64, st.ip_id, &dg, &mut pkt);
            out_p.push(pkt);
            if let Some(flow) = st.udp.get_mut(&f.session) {
                flow.last = Instant::now();
            }
        }
        msg::PING => {
            out_f.push(Frame::new(msg::PONG, 0, &f.payload));
        }
        msg::PONG => {
            if let Some(sent) = frame::parse_ping(&f.payload) {
                let now = crate::util::now_ms();
                if now >= sent {
                    stats.rtt_ms.store((now - sent).min(9_999) as u32, Ordering::Relaxed);
                }
            }
        }
        msg::HELLO => {
            if let Some(&ver) = f.payload.first() {
                stats.peer_ver.store(ver, Ordering::Relaxed);
            }
            if let Some(&role) = f.payload.get(1) {
                stats.peer_role.store(role, Ordering::Relaxed);
                log.line(&format!(
                    "상대 폰 연결됨 — {}",
                    if role == frame::ROLE_SERVER {
                        "인터넷 주기(서버)"
                    } else {
                        "인터넷 받기(클라이언트)"
                    }
                ));
            }
            out_f.push(Frame::new(msg::HELLO_ACK, 0, &frame::hello_payload(frame::ROLE_CLIENT)));
        }
        msg::HELLO_ACK => {
            if let Some(&ver) = f.payload.first() {
                stats.peer_ver.store(ver, Ordering::Relaxed);
            }
            if let Some(&role) = f.payload.get(1) {
                stats.peer_role.store(role, Ordering::Relaxed);
            }
        }
        _ => {}
    }
}