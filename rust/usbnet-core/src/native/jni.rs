//! 자바(`com.hsh.usbnet.Native`) ↔ Rust. fd 와 숫자만 주고받는다.

use std::os::raw::c_void;
use std::sync::{Arc, Mutex};

use crate::stats::{Snapshot, LINK_DOWN};

use super::engine::{Engine, EngineConfig};

static ENGINE: Mutex<Option<Arc<Engine>>> = Mutex::new(None);

fn current() -> Option<Arc<Engine>> {
    ENGINE.lock().ok().and_then(|g| g.as_ref().cloned())
}

fn snapshot() -> Snapshot {
    current()
        .map(|e| e.snapshot())
        .unwrap_or_else(|| {
            let mut s = Snapshot::default();
            s.link = LINK_DOWN;
            s.peer_role = 255;
            s
        })
}

/// fd 를 넘겨 터널 엔진을 시작한다. 0 = 성공, -1 = 실패.
#[no_mangle]
pub extern "C" fn Java_com_hsh_usbnet_Native_start(
    _env: *mut c_void,
    _class: *mut c_void,
    usb_in: i32,
    usb_out: i32,
    tun: i32,
    log: i32,
    role: i32,
) -> i32 {
    if let Ok(mut g) = ENGINE.lock() {
        if let Some(old) = g.take() {
            old.stop();
        }
    }
    let cfg = EngineConfig {
        usb_in,
        usb_out,
        tun,
        log,
        role,
    };
    match Engine::start(cfg) {
        Ok(e) => {
            if let Ok(mut g) = ENGINE.lock() {
                *g = Some(e);
            }
            0
        }
        Err(_) => -1,
    }
}

#[no_mangle]
pub extern "C" fn Java_com_hsh_usbnet_Native_stop(_env: *mut c_void, _class: *mut c_void) -> i32 {
    let engine = ENGINE.lock().ok().and_then(|mut g| g.take());
    match engine {
        Some(e) => {
            e.stop();
            0
        }
        None => 0,
    }
}

#[no_mangle]
pub extern "C" fn Java_com_hsh_usbnet_Native_rxBytes(_env: *mut c_void, _class: *mut c_void) -> i64 {
    snapshot().link_rx as i64
}

#[no_mangle]
pub extern "C" fn Java_com_hsh_usbnet_Native_txBytes(_env: *mut c_void, _class: *mut c_void) -> i64 {
    snapshot().link_tx as i64
}

#[no_mangle]
pub extern "C" fn Java_com_hsh_usbnet_Native_conns(_env: *mut c_void, _class: *mut c_void) -> i32 {
    snapshot().conns
}

#[no_mangle]
pub extern "C" fn Java_com_hsh_usbnet_Native_rttMs(_env: *mut c_void, _class: *mut c_void) -> i32 {
    snapshot().rtt_ms as i32
}

#[no_mangle]
pub extern "C" fn Java_com_hsh_usbnet_Native_peerRole(_env: *mut c_void, _class: *mut c_void) -> i32 {
    snapshot().peer_role as i32
}

#[no_mangle]
pub extern "C" fn Java_com_hsh_usbnet_Native_linkState(_env: *mut c_void, _class: *mut c_void) -> i32 {
    snapshot().link as i32
}

/// 터널을 지나간 TCP/UDP 흐름 수(연결 수 표시용 보조).
#[no_mangle]
pub extern "C" fn Java_com_hsh_usbnet_Native_tcpOpen(_env: *mut c_void, _class: *mut c_void) -> i64 {
    snapshot().tcp_open as i64
}

#[no_mangle]
pub extern "C" fn Java_com_hsh_usbnet_Native_udpOpen(_env: *mut c_void, _class: *mut c_void) -> i64 {
    snapshot().udp_open as i64
}

#[no_mangle]
pub extern "C" fn Java_com_hsh_usbnet_Native_version(_env: *mut c_void, _class: *mut c_void) -> i32 {
    1_00_03
}
