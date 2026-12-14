package com.hsh.usbnet;

/** Rust 코어(`libusbnet.so`)와 자바 사이의 다리. fd 와 숫자만 주고받는다. */
public final class Native {
    static {
        System.loadLibrary("usbnet");
    }

    private Native() {}

    /** USB 파이프(자바→네이티브), USB 파이프(네이티브→자바), TUN, 로그 파이프 fd 로 엔진을 시작한다. 0 = 성공. */
    public static native int start(int usbIn, int usbOut, int tun, int log, int role);

    /** 엔진과 그 스레드를 멈춘다. */
    public static native int stop();

    public static native long rxBytes();

    public static native long txBytes();

    public static native int conns();

    public static native int rttMs();

    /** 상대 폰 역할: 0 = 인터넷 주기(서버), 1 = 인터넷 받기(클라이언트), 255 = 모름. */
    public static native int peerRole();

    /** 링크 상태: 0 = 끊김, 1 = 살아 있음, 2 = 오류. */
    public static native int linkState();

    public static native long tcpOpen();

    public static native long udpOpen();

    public static native int version();
}
