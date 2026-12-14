//! ICMP Echo 요청에 로컬에서 Echo 응답을 만든다.
//!
//! 인터넷을 받는 폰은 실제 인터넷으로 ICMP 를 내보낼 수 없으므로(비루팅 앱은
//! raw 소켓을 열 수 없다) `ping` 같은 도구에는 터널 자체가 살아 있다는 것만
//! 알려 주도록 즉시 응답한다.

use crate::ipv4::checksum;

pub const TYPE_ECHO_REPLY: u8 = 0;
pub const TYPE_ECHO_REQUEST: u8 = 8;

pub fn is_echo_request(payload: &[u8]) -> bool {
    payload.len() >= 8 && payload[0] == TYPE_ECHO_REQUEST && payload[1] == 0
}

/// Echo 요청을 Echo 응답으로 바꾼다(타입 0, 체크섬 재계산).
pub fn echo_reply(request: &[u8]) -> Vec<u8> {
    let mut reply = request.to_vec();
    reply[0] = TYPE_ECHO_REPLY;
    reply[1] = 0;
    reply[2] = 0;
    reply[3] = 0;
    let sum = checksum(&reply);
    reply[2] = (sum >> 8) as u8;
    reply[3] = sum as u8;
    reply
}

#[cfg(test)]
mod tests {
    use super::*;

    fn echo_request(id: u16, seq: u16) -> Vec<u8> {
        let mut p = vec![TYPE_ECHO_REQUEST, 0, 0, 0];
        p.extend_from_slice(&id.to_be_bytes());
        p.extend_from_slice(&seq.to_be_bytes());
        p.extend_from_slice(b"abcdefgh");
        let sum = checksum(&p);
        p[2] = (sum >> 8) as u8;
        p[3] = sum as u8;
        p
    }

    #[test]
    fn request_is_detected_and_answered() {
        let req = echo_request(0x1234, 1);
        assert!(is_echo_request(&req));
        let rep = echo_reply(&req);
        assert_eq!(rep[0], TYPE_ECHO_REPLY);
        assert_eq!(&rep[4..], &req[4..]);
        // 체크섬이 유효하다: 합이 0.
        assert_eq!(checksum(&rep), 0);
    }

    #[test]
    fn other_icmp_is_ignored() {
        assert!(!is_echo_request(&[0, 0, 0, 0, 0, 0, 0, 0]));
        assert!(!is_echo_request(&[8, 1, 0, 0, 0, 0, 0, 0]));
    }
}
