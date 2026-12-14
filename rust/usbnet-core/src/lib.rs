//! RustUsbNet — 순수 Rust USB-C 인터넷 공유 터널.
//!
//! 두 안드로이드 폰을 USB-C 케이블로 이어 만든 **양방향 바이트 파이프** 위에서
//! 동작하는 인터넷 공유 터널이다. 외부 크레이트 없이 `std` 만 쓴다
//! (`[dependencies]` 는 비어 있고, 안드로이드에서는 bionic 의 `dup`/`poll`/`shutdown`
//! 심볼만 직접 가져다 쓴다).
//!
//! * [`frame`] — USB 바이트 스트림 위의 길이/타입/세션/CRC 프레이밍
//! * [`ipv4`] [`tcpseg`] [`udpseg`] [`icmpv4`] — 체크섬을 직접 다루는 패킷 계층
//! * [`client`] — 인터넷을 받는 폰: TUN 패킷 ↔ 경량 사용자 공간 TCP/UDP 스택 ↔ 프레임
//! * [`server`] — 인터넷을 주는 폰: 프레임 ↔ 실제 `std::net` 소켓 중계
//! * [`native`] — 안드로이드 접착제(JNI 진입점 + fd 읽기/쓰기 스레드)

pub mod client;
pub mod crc;
pub mod frame;
pub mod icmpv4;
pub mod ipv4;
pub mod linkio;
pub mod log;
pub mod native;
pub mod server;
pub mod stats;
pub mod tcpseg;
pub mod udpseg;
pub mod util;

/// 인터넷을 받는 폰의 VPN TUN MTU. USB 프레임 한 개가 이 크기를 넘지 않는다.
pub const MTU: usize = 1500;

/// VPN 안쪽 주소. `VpnService.Builder` 와 반드시 같아야 한다.
pub const TUN_IP: [u8; 4] = [10, 66, 0, 2];
pub const TUN_PREFIX: u8 = 24;
pub const TUN_DNS: [[u8; 4]; 2] = [[8, 8, 8, 8], [1, 1, 1, 1]];
pub const TUN_GATEWAY: [u8; 4] = [10, 66, 0, 1];
