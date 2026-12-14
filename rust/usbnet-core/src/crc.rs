//! CRC-16/CCITT-FALSE (poly 0x1021, init 0xFFFF, 반사 없음, xorout 없음).
//!
//! USB 파이프에서 바이트가 깨지면 프레임 전체를 버리도록 검출에만 쓴다.

const fn make_table() -> [u16; 256] {
    let mut table = [0u16; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = (i as u16) << 8;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

static TABLE: [u16; 256] = make_table();

pub fn crc16(data: &[u8]) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for &b in data {
        crc = (crc << 8) ^ TABLE[(((crc >> 8) as u8) ^ b) as usize];
    }
    crc
}

/// 여러 조각을 이어 붙인 것처럼 계산한다(프레임 헤더 + 페이로드).
pub fn crc16_parts(parts: &[&[u8]]) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for part in parts {
        for &b in *part {
            crc = (crc << 8) ^ TABLE[(((crc >> 8) as u8) ^ b) as usize];
        }
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_value() {
        // CRC-16/CCITT-FALSE 표준 검사값.
        assert_eq!(crc16(b"123456789"), 0x29B1);
    }

    #[test]
    fn empty_and_single() {
        assert_eq!(crc16(b""), 0xFFFF);
        assert_eq!(crc16(b"\x00"), 0xE1F0);
    }

    #[test]
    fn parts_match_joined() {
        let joined = b"RustUsbNet-pure-rust-tunnel";
        let (a, b) = joined.split_at(9);
        assert_eq!(crc16(joined), crc16_parts(&[a, b]));
    }

    #[test]
    fn detects_single_bit_flip() {
        let mut data = b"hello usb tunnel".to_vec();
        let before = crc16(&data);
        data[3] ^= 0x01;
        assert_ne!(before, crc16(&data));
    }
}
