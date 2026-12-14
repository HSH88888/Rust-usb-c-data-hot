//! USB 바이트 스트림 위의 프레이밍.
//!
//! ```text
//! +------+-------+--------+---------+---------+---------+-------+-------+
//! | type | flags | length | session | payload ...       | crc16         |
//! | 1B   | 1B    | 2B BE  | 4B BE   | length 바이트     | 2B BE         |
//! +------+-------+--------+---------+---------+---------+-------+-------+
//! ```
//!
//! CRC-16 은 헤더 8바이트와 페이로드 전체에 걸쳐 계산한다.

use std::io::{self, Read};

use crate::crc::crc16;
use crate::ipv4::{PROTO_TCP, PROTO_UDP};

pub const HEADER_LEN: usize = 8;
pub const TRAILER_LEN: usize = 2;
/// 한 프레임 페이로드의 최대 크기 — 32KB.
///
/// 예전에는 MTU 1500 을 담는 1600 이었다. 그러면 중계 스레드가 1400바이트마다
/// 프레임을 하나씩 만들고 `Mutex` 잠금 + `flush()` 를 그만큼 반복해야 해서
/// 속도가 USB 대역폭이 아니라 잠금 횟수에 묶였다. 길이 필드는 `u16`(최대 65535)이라
/// 32768 은 그대로 들어간다.
pub const MAX_PAYLOAD: usize = 32 * 1024;

/// 프레임 형식 판(HELLO 페이로드 첫 바이트).
///
/// * 1 — 1600바이트 프레임까지(≤ v1.0.2)
/// * 2 — 32768바이트 프레임까지(v1.0.3~)
///
/// 상대가 어느 판인지 모르면 1로 본다 — 그래야 구버전 폰과 이어도 프레임이 잘리지 않는다.
pub const PROTO_VER: u8 = 2;

/// 구버전(프로토콜 1) 상대에게 보낼 때의 프레임 페이로드 상한.
pub const LEGACY_PAYLOAD: usize = 1600;

pub mod msg {
    /// 링크 인사: payload = [ver, role]
    pub const HELLO: u8 = 0x01;
    pub const HELLO_ACK: u8 = 0x02;
    /// TCP 새 연결: payload = dst_ip(4) dst_port(2)
    pub const TCP_OPEN: u8 = 0x10;
    pub const TCP_OPEN_OK: u8 = 0x11;
    /// payload = 실패 코드 1바이트
    pub const TCP_OPEN_FAIL: u8 = 0x12;
    pub const TCP_DATA: u8 = 0x13;
    /// payload = 닫힘 사유 1바이트
    pub const TCP_CLOSE: u8 = 0x14;
    /// UDP 흐름 생성: payload = dst_ip(4) dst_port(2)
    pub const UDP_OPEN: u8 = 0x20;
    /// payload = 데이터그램 본문
    pub const UDP_DGRAM: u8 = 0x21;
    /// payload = 송신 시각(ms, u64 BE)
    pub const PING: u8 = 0x30;
    pub const PONG: u8 = 0x31;
}

pub const CLOSE_FIN: u8 = 0;
pub const CLOSE_RST: u8 = 1;
pub const CLOSE_TIMEOUT: u8 = 2;
pub const CLOSE_ERROR: u8 = 3;

pub const FAIL_REFUSED: u8 = 1;
pub const FAIL_TIMEOUT: u8 = 2;
pub const FAIL_ERROR: u8 = 3;

pub const ROLE_SERVER: u8 = 0;
pub const ROLE_CLIENT: u8 = 1;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub typ: u8,
    pub flags: u8,
    pub session: u32,
    pub payload: Vec<u8>,
}

impl Frame {
    pub fn new(typ: u8, session: u32, payload: &[u8]) -> Frame {
        Frame {
            typ,
            flags: 0,
            session,
            payload: payload.to_vec(),
        }
    }

    /// 인코딩한다. `payload` 가 [`MAX_PAYLOAD`] 를 넘으면 호출자가 나눠야 한다
    /// (여기서는 안전하게 자르고 넘어간다 — 보내는 쪽에서 chunk 로 나누는 것이 정상 경로).
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.clear();
        out.reserve(HEADER_LEN + self.payload.len() + TRAILER_LEN);
        let len = self.payload.len().min(MAX_PAYLOAD) as u16;
        out.push(self.typ);
        out.push(self.flags);
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(&self.session.to_be_bytes());
        out.extend_from_slice(&self.payload[..len as usize]);
        let sum = crc16(out);
        out.extend_from_slice(&sum.to_be_bytes());
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum FrameError {
    BadLength,
    BadCrc,
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FrameError::BadLength => write!(f, "frame length out of range"),
            FrameError::BadCrc => write!(f, "frame crc mismatch"),
        }
    }
}

/// 헤더 + 페이로드 + CRC 로부터 프레임을 복원한다.
pub fn decode(buf: &[u8]) -> Result<Frame, FrameError> {
    if buf.len() < HEADER_LEN + TRAILER_LEN {
        return Err(FrameError::BadLength);
    }
    let len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
    if len > MAX_PAYLOAD {
        return Err(FrameError::BadLength);
    }
    let end = HEADER_LEN + len;
    if buf.len() < end + TRAILER_LEN {
        return Err(FrameError::BadLength);
    }
    let want = u16::from_be_bytes([buf[end], buf[end + 1]]);
    if crc16(&buf[..end]) != want {
        return Err(FrameError::BadCrc);
    }
    Ok(Frame {
        typ: buf[0],
        flags: buf[1],
        session: u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]),
        payload: buf[HEADER_LEN..end].to_vec(),
    })
}

/// 스트림에서 프레임을 하나씩 꺼낸다. EOF 는 `Ok(None)`.
pub struct FrameReader<R: Read> {
    inner: R,
    frame: Vec<u8>,
    bad_crc: u64,
}

impl<R: Read> FrameReader<R> {
    pub fn new(inner: R) -> Self {
        FrameReader {
            inner,
            frame: Vec::with_capacity(2048),
            bad_crc: 0,
        }
    }

    pub fn bad_crc(&self) -> u64 {
        self.bad_crc
    }

    pub fn read_frame(&mut self) -> io::Result<Option<Frame>> {
        let mut header = [0u8; HEADER_LEN];
        match read_fully(&mut self.inner, &mut header)? {
            false => return Ok(None),
            true => {}
        }
        let len = u16::from_be_bytes([header[2], header[3]]) as usize;
        if len > MAX_PAYLOAD {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("frame length {len} out of range"),
            ));
        }
        self.frame.clear();
        self.frame.extend_from_slice(&header);
        self.frame.resize(HEADER_LEN + len + TRAILER_LEN, 0);
        if !read_fully(&mut self.inner, &mut self.frame[HEADER_LEN..])? {
            return Ok(None);
        }
        match decode(&self.frame) {
            Ok(f) => Ok(Some(f)),
            Err(FrameError::BadCrc) => {
                self.bad_crc += 1;
                // 깨진 프레임 하나는 버리고 계속 읽는다.
                self.read_frame()
            }
            Err(e) => Err(io::Error::new(io::ErrorKind::InvalidData, e.to_string())),
        }
    }
}

/// 정확히 buf 를 채우고, 중간에 EOF 면 false.
fn read_fully<R: Read>(r: &mut R, buf: &mut [u8]) -> io::Result<bool> {
    let mut filled = 0;
    while filled < buf.len() {
        match r.read(&mut buf[filled..]) {
            Ok(0) => return Ok(false),
            Ok(n) => filled += n,
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(ref e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(false),
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

// --- 메시지별 페이로드 도우미 -------------------------------------------

pub fn hello_payload(role: u8) -> [u8; 2] {
    [PROTO_VER, role]
}

pub fn open_payload(dst: [u8; 4], port: u16) -> [u8; 6] {
    let mut p = [0u8; 6];
    p[..4].copy_from_slice(&dst);
    p[4..6].copy_from_slice(&port.to_be_bytes());
    p
}

pub fn parse_open(payload: &[u8]) -> Option<([u8; 4], u16)> {
    if payload.len() < 6 {
        return None;
    }
    Some((
        [payload[0], payload[1], payload[2], payload[3]],
        u16::from_be_bytes([payload[4], payload[5]]),
    ))
}

pub fn ping_payload(sent_ms: u64) -> [u8; 8] {
    sent_ms.to_be_bytes()
}

pub fn parse_ping(payload: &[u8]) -> Option<u64> {
    if payload.len() < 8 {
        return None;
    }
    Some(u64::from_be_bytes([
        payload[0], payload[1], payload[2], payload[3], payload[4], payload[5], payload[6], payload[7],
    ]))
}

/// 세그먼트/데이터그램 체크섬 검증(수신 패킷을 버릴지 판단).
pub fn segment_checksum_ok(proto: u8, src: [u8; 4], dst: [u8; 4], payload: &[u8]) -> bool {
    match proto {
        PROTO_TCP => crate::tcpseg::verify(src, dst, payload),
        PROTO_UDP => crate::udpseg::verify(src, dst, payload),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_decode_roundtrip() {
        let f = Frame::new(msg::TCP_DATA, 0xDEADBEEF, b"hello world");
        let mut buf = Vec::new();
        f.encode(&mut buf);
        assert_eq!(buf.len(), HEADER_LEN + 11 + TRAILER_LEN);
        assert_eq!(decode(&buf).unwrap(), f);
    }

    #[test]
    fn empty_payload_frame() {
        let f = Frame::new(msg::TCP_OPEN_OK, 7, &[]);
        let mut buf = Vec::new();
        f.encode(&mut buf);
        assert_eq!(buf.len(), HEADER_LEN + TRAILER_LEN);
        assert_eq!(decode(&buf).unwrap(), f);
    }

    #[test]
    fn corrupted_payload_detected() {
        let mut buf = Vec::new();
        Frame::new(msg::UDP_DGRAM, 3, b"datagram").encode(&mut buf);
        buf[10] ^= 0x01;
        assert_eq!(decode(&buf), Err(FrameError::BadCrc));
    }

    #[test]
    fn truncated_frame_rejected() {
        let mut buf = Vec::new();
        Frame::new(msg::PING, 0, &[0; 8]).encode(&mut buf);
        assert_eq!(decode(&buf[..buf.len() - 1]), Err(FrameError::BadLength));
        assert_eq!(decode(&[0u8; 3]), Err(FrameError::BadLength));
    }

    /// `encode` 는 버퍼를 비우고 쓰므로, 이어 붙이려면 따로 인코딩한다.
    fn push(stream: &mut Vec<u8>, frame: Frame) {
        let mut tmp = Vec::new();
        frame.encode(&mut tmp);
        stream.extend_from_slice(&tmp);
    }

    #[test]
    fn reader_yields_frames_then_eof() {
        let mut stream = Vec::new();
        push(&mut stream, Frame::new(msg::HELLO, 0, &hello_payload(ROLE_CLIENT)));
        push(&mut stream, Frame::new(msg::TCP_OPEN, 5, &open_payload([1, 2, 3, 4], 443)));
        let mut r = FrameReader::new(&stream[..]);
        let a = r.read_frame().unwrap().unwrap();
        assert_eq!(a.typ, msg::HELLO);
        let b = r.read_frame().unwrap().unwrap();
        assert_eq!(b.session, 5);
        assert_eq!(parse_open(&b.payload), Some(([1, 2, 3, 4], 443)));
        assert!(r.read_frame().unwrap().is_none());
    }

    #[test]
    fn reader_skips_bad_crc_frame() {
        let mut stream = Vec::new();
        push(&mut stream, Frame::new(msg::PING, 1, &ping_payload(10)));
        push(&mut stream, Frame::new(msg::PONG, 1, &ping_payload(10)));
        stream[9] ^= 0xFF; // 첫 프레임(PING) 페이로드 훼손
        let mut r = FrameReader::new(&stream[..]);
        let f = r.read_frame().unwrap().unwrap();
        assert_eq!(f.typ, msg::PONG);
        assert_eq!(r.bad_crc(), 1);
    }

    #[test]
    fn oversize_length_is_an_error() {
        let mut stream = vec![msg::PING, 0, 0xFF, 0xFF, 0, 0, 0, 1];
        stream.extend_from_slice(&[0u8; 8]);
        let mut r = FrameReader::new(&stream[..]);
        assert!(r.read_frame().is_err());
    }

    #[test]
    fn max_payload_frame_roundtrip() {
        // 32KB 한 프레임이 그대로 인코딩·디코딩된다(u16 길이 필드 범위 안).
        let payload: Vec<u8> = (0..MAX_PAYLOAD).map(|i| (i % 251) as u8).collect();
        let f = Frame::new(msg::TCP_DATA, 42, &payload);
        let mut buf = Vec::new();
        f.encode(&mut buf);
        assert_eq!(buf.len(), HEADER_LEN + MAX_PAYLOAD + TRAILER_LEN);
        let back = decode(&buf).unwrap();
        assert_eq!(back.payload, payload);

        // 스트림 리더로도 같은 크기가 온전히 나온다.
        let mut r = FrameReader::new(&buf[..]);
        let g = r.read_frame().unwrap().unwrap();
        assert_eq!(g.payload.len(), MAX_PAYLOAD);
        assert_eq!(g.payload, payload);
    }

    #[test]
    fn length_just_over_max_is_rejected() {
        // MAX_PAYLOAD + 1 은 프레임 경계를 믿을 수 없으므로 거부한다.
        let mut buf = vec![msg::TCP_DATA, 0];
        buf.extend_from_slice(&((MAX_PAYLOAD + 1) as u16).to_be_bytes());
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.resize(HEADER_LEN + MAX_PAYLOAD + 1 + TRAILER_LEN, 0);
        assert_eq!(decode(&buf), Err(FrameError::BadLength));
    }

    #[test]
    fn hello_payload_carries_proto_version() {
        let p = hello_payload(ROLE_CLIENT);
        assert_eq!(p[0], PROTO_VER);
        assert_eq!(p[1], ROLE_CLIENT);
    }
}
