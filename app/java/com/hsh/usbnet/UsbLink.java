package com.hsh.usbnet;

import android.app.PendingIntent;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.hardware.usb.UsbAccessory;
import android.hardware.usb.UsbConstants;
import android.hardware.usb.UsbDevice;
import android.hardware.usb.UsbDeviceConnection;
import android.hardware.usb.UsbEndpoint;
import android.hardware.usb.UsbInterface;
import android.hardware.usb.UsbManager;
import android.os.Build;
import android.os.Handler;
import android.os.Looper;
import android.os.ParcelFileDescriptor;

import java.io.FileInputStream;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.nio.charset.StandardCharsets;
import java.util.Map;

/**
 * USB-C 물리 계층. 어느 폰이 USB Host 가 되든 상관없이 같은 양방향 바이트 스트림을
 * 만들어 Rust 코어(파이프 fd)에 연결한다.
 *
 * <ul>
 *   <li><b>Host 인 폰</b>: 붙은 기기를 AOA 2.0 액세서리로 전환(51/52/53 컨트롤 전송)한 뒤
 *       재열거된 액세서리의 BULK IN/OUT 으로 읽고 쓴다.</li>
 *   <li><b>Device 인 폰</b>: {@code ACTION_USB_ACCESSORY_ATTACHED} 로 앱이 뜨면
 *       {@code openAccessory()} 의 파일 스트림으로 읽고 쓴다.</li>
 * </ul>
 */
public final class UsbLink {

    public interface Listener {
        void onUsbUp(String how);

        void onUsbDown(String reason);

        void onNote(String line);
    }

    // AOA
    private static final int AOA_GET_PROTOCOL = 51;
    private static final int AOA_SEND_STRING = 52;
    private static final int AOA_START_ACCESSORY = 53;
    private static final int VID_GOOGLE = 0x18D1;
    /** AOA 액세서리로 재열거된 구글 VID 제품 ID 대역: 2D00(액세서리) ~ 2D05. */
    private static final int PID_AOA = 0x2D00;
    /** 2D01 은 ADB 가 붙은 AOA 액세서리다(갤럭시가 이 값으로 붙는다). */
    private static final int PID_AOA_ADB = 0x2D01;
    private static final int PID_AOA_MAX = 0x2D05;
    private static final String MANUFACTURER = "HSH";
    private static final String MODEL = "RustUsbNet";
    private static final String DESCRIPTION = "Pure Rust USB Internet";
    private static final String AOA_VERSION = "1.0";

    private static final String ACTION_PERMISSION = "com.hsh.usbnet.USB_PERMISSION";

    private final Context ctx;
    private final UsbManager usb;
    private final Listener listener;
    private final Handler main = new Handler(Looper.getMainLooper());

    private int role;
    private volatile boolean running;
    private boolean registered;
    private boolean nativeStarted;

    private ParcelFileDescriptor[] up;
    private ParcelFileDescriptor[] down;
    private ParcelFileDescriptor[] logp;
    private OutputStream toNative;
    private InputStream fromNative;
    private InputStream logIn;

    private volatile UsbChan chan;
    private Thread pumpIn;
    private Thread pumpOut;
    private String linkName = "";
    private int aoaTries;

    private final BroadcastReceiver receiver = new BroadcastReceiver() {
        @Override
        public void onReceive(Context context, Intent intent) {
            String action = intent.getAction();
            if (action == null) {
                return;
            }
            switch (action) {
                case ACTION_PERMISSION:
                    onPermissionResult(intent);
                    break;
                case UsbManager.ACTION_USB_DEVICE_ATTACHED: {
                    UsbDevice dev = deviceOf(intent);
                    onNote("USB 기기 연결됨: " + describe(dev));
                    if (dev != null) {
                        attachDevice(dev);
                    }
                    break;
                }
                case UsbManager.ACTION_USB_DEVICE_DETACHED: {
                    UsbDevice dev = deviceOf(intent);
                    onNote("USB 기기 분리됨");
                    if (chan != null) {
                        down("USB 기기가 분리되었습니다");
                    } else if (dev != null) {
                        connect();
                    }
                    break;
                }
                case UsbManager.ACTION_USB_ACCESSORY_ATTACHED: {
                    UsbAccessory acc = accessoryOf(intent);
                    onNote("USB 액세서리 연결됨");
                    if (acc != null) {
                        openAccessory(acc);
                    } else {
                        // 인텐트에 액세서리가 실려 오지 않는 기기 — 목록에서 다시 찾는다.
                        connect();
                    }
                    break;
                }
                case UsbManager.ACTION_USB_ACCESSORY_DETACHED:
                    onNote("USB 액세서리 분리됨");
                    down("USB 액세서리가 분리되었습니다");
                    break;
                default:
                    break;
            }
        }
    };

    public UsbLink(Context ctx, Listener listener) {
        this.ctx = ctx.getApplicationContext();
        this.listener = listener;
        this.usb = (UsbManager) ctx.getSystemService(Context.USB_SERVICE);
    }

    public String describeLink() {
        return linkName;
    }

    public boolean isConnected() {
        return chan != null;
    }

    // --- 세션 -------------------------------------------------------------

    /** 터널 엔진을 시작하고 USB 를 찾는다. role: 0 = 주기(서버), 1 = 받기(클라이언트). */
    public void begin(int role, int tunFd) {
        this.role = role;
        if (usb == null) {
            onNote("이 기기에는 USB 서비스가 없습니다");
            return;
        }
        if (!startEngine(tunFd)) {
            return;
        }
        registerReceivers();
        connect();
    }

    private boolean startEngine(int tunFd) {
        try {
            up = ParcelFileDescriptor.createPipe();
            down = ParcelFileDescriptor.createPipe();
            logp = ParcelFileDescriptor.createPipe();

            int rc = Native.start(up[0].getFd(), down[1].getFd(), tunFd, logp[1].getFd(), role);
            if (rc != 0) {
                onNote("터널 엔진 시작 실패 (code " + rc + ")");
                return false;
            }
            nativeStarted = true;

            toNative = new ParcelFileDescriptor.AutoCloseOutputStream(up[1]);
            fromNative = new ParcelFileDescriptor.AutoCloseInputStream(down[0]);
            logIn = new ParcelFileDescriptor.AutoCloseInputStream(logp[0]);
            // 네이티브가 dup 했으므로 자바가 쓰지 않는 끝은 닫는다.
            closeQuietly(up[0]);
            closeQuietly(down[1]);
            closeQuietly(logp[1]);
            up[0] = null;
            down[1] = null;
            logp[1] = null;

            readLog(logIn);
            running = true;
            onNote("터널 엔진 준비 완료 (순수 Rust 코어 v" + versionText() + ")");
            return true;
        } catch (IOException e) {
            onNote("파이프 생성 실패: " + e);
            return false;
        }
    }

    public void stop() {
        running = false;
        unregisterReceivers();
        if (chan != null) {
            chan.close();
            chan = null;
        }
        if (nativeStarted) {
            Native.stop();
            nativeStarted = false;
        }
        closeQuietly(toNative);
        closeQuietly(fromNative);
        closeQuietly(logIn);
        toNative = null;
        fromNative = null;
        logIn = null;
        linkName = "";
        onNote("터널 중지");
    }

    // --- USB 찾기 ---------------------------------------------------------

    private void registerReceivers() {
        if (registered) {
            return;
        }
        IntentFilter f = new IntentFilter();
        f.addAction(ACTION_PERMISSION);
        f.addAction(UsbManager.ACTION_USB_DEVICE_ATTACHED);
        f.addAction(UsbManager.ACTION_USB_DEVICE_DETACHED);
        f.addAction(UsbManager.ACTION_USB_ACCESSORY_ATTACHED);
        f.addAction(UsbManager.ACTION_USB_ACCESSORY_DETACHED);
        if (Build.VERSION.SDK_INT >= 33) {
            ctx.registerReceiver(receiver, f, Context.RECEIVER_EXPORTED);
        } else {
            ctx.registerReceiver(receiver, f);
        }
        registered = true;
    }

    private void unregisterReceivers() {
        if (!registered) {
            return;
        }
        try {
            ctx.unregisterReceiver(receiver);
        } catch (IllegalArgumentException ignored) {
        }
        registered = false;
    }

    /** 지금 붙어 있는 USB 를 찾아 연결을 시도한다. */
    public void connect() {
        if (!running || chan != null) {
            return;
        }
        // 1) 이 폰이 Device(액세서리)로 붙은 경우
        UsbAccessory[] accs = null;
        try {
            accs = usb.getAccessoryList();
        } catch (Exception e) {
            onNote("액세서리 목록 조회 실패: " + e);
        }
        if (accs != null && accs.length > 0) {
            openAccessory(accs[0]);
            return;
        }
        // 2) 이 폰이 Host 인 경우
        Map<String, UsbDevice> devices = usb.getDeviceList();
        UsbDevice plain = null;
        for (UsbDevice dev : devices.values()) {
            if (isAoaAccessory(dev)) {
                attachDevice(dev);
                return;
            }
            if (plain == null) {
                plain = dev;
            }
        }
        if (plain != null) {
            attachDevice(plain);
            return;
        }
        setStatus("USB-C 케이블을 기다리는 중");
    }

    private void attachDevice(UsbDevice dev) {
        if (chan != null) {
            return;
        }
        if (isAoaAccessory(dev)) {
            openBulk(dev);
        } else {
            startAccessory(dev);
        }
    }

    private static boolean isAoaAccessory(UsbDevice dev) {
        if (dev == null) {
            return false;
        }
        int vid = dev.getVendorId();
        int pid = dev.getProductId();
        // 갤럭시 등은 AOA 로 바뀌면 2D00 이 아니라 2D01(ADB)·2D02~2D05 로 붙기도 한다.
        return vid == VID_GOOGLE && pid >= PID_AOA && pid <= PID_AOA_MAX;
    }

    /** 권한 응답 인텐트를 확인하고, 허용된 경우에만 다시 연결한다. */
    private void onPermissionResult(Intent intent) {
        boolean hasFlag = intent.hasExtra(UsbManager.EXTRA_PERMISSION_GRANTED);
        boolean granted = intent.getBooleanExtra(UsbManager.EXTRA_PERMISSION_GRANTED, false);
        if (!hasFlag) {
            // 결과 플래그를 싣지 않는 기기도 있다 — 실제 권한 상태로 판단한다.
            granted = anyPermissionGranted();
        }
        onNote((intent.hasExtra(UsbManager.EXTRA_PERMISSION_GRANTED)
                ? "USB 권한 응답: "
                : "USB 권한 응답(플래그 없음): ") + (granted ? "허용" : "거부"));
        if (granted) {
            connect();
        } else {
            setStatus("USB 권한이 거부되었습니다 — 케이블을 다시 꽂아 주세요");
        }
    }

    private boolean anyPermissionGranted() {
        try {
            UsbAccessory[] accs = usb.getAccessoryList();
            if (accs != null) {
                for (UsbAccessory a : accs) {
                    if (usb.hasPermission(a)) {
                        return true;
                    }
                }
            }
        } catch (Exception ignored) {
        }
        try {
            for (UsbDevice d : usb.getDeviceList().values()) {
                if (usb.hasPermission(d)) {
                    return true;
                }
            }
        } catch (Exception ignored) {
        }
        return false;
    }

    /** 상대 폰을 AOA 액세서리로 전환한다. */
    private void startAccessory(UsbDevice dev) {
        if (!usb.hasPermission(dev)) {
            onNote("USB 권한을 요청합니다");
            requestPermission(dev, null);
            return;
        }
        UsbDeviceConnection conn = usb.openDevice(dev);
        if (conn == null) {
            onNote("USB 기기를 열 수 없습니다");
            return;
        }
        try {
            int proto = getProtocol(conn);
            onNote("상대 기기 AOA 프로토콜 " + proto + " (" + describe(dev) + ")");
            if (proto < 1) {
                onNote("상대 기기가 AOA(액세서리) 모드를 지원하지 않습니다");
                return;
            }
            if (proto >= 2) {
                sendString(conn, 0, MANUFACTURER);
                sendString(conn, 1, MODEL);
                sendString(conn, 2, DESCRIPTION);
                sendString(conn, 3, AOA_VERSION);
            }
            int r = conn.controlTransfer(0x40, AOA_START_ACCESSORY, 0, 0, null, 0, 2000);
            onNote("액세서리 전환 요청 " + (r >= 0 ? "성공" : "실패"));
        } finally {
            conn.close();
        }
        setStatus("상대 폰을 액세서리로 전환하는 중");
        scanForAccessory(0);
    }

    private int getProtocol(UsbDeviceConnection conn) {
        byte[] buf = new byte[2];
        int r = conn.controlTransfer(0xC0, AOA_GET_PROTOCOL, 0, 0, buf, 2, 2000);
        if (r == 2) {
            return (buf[0] & 0xFF) | ((buf[1] & 0xFF) << 8);
        }
        return -1;
    }

    /**
     * AOA 52(SEND_STRING). 규격은 UTF-8 + NUL 종료다.
     *
     * <p>예전 UTF-16LE 로 보내면 {@code "HSH\0"} 이 {@code 48 00 53 00 48 00 00 00} 이 되어,
     * 상대 커널이 첫 NUL 에서 끊어 {@code "H"} 한 글자만 받는다. 그러면 액세서리 설명자가
     * {@code accessory_filter.xml} 의 {@code manufacturer="HSH"} 와 맞지 않아, 상대 폰이
     * "이 액세서리와 함께 쓸 앱이 없다(다른 앱을 연결하라)" 고 띄운다.</p>
     */
    private void sendString(UsbDeviceConnection conn, int index, String value) {
        byte[] data = (value + "\u0000").getBytes(StandardCharsets.UTF_8);
        int r = conn.controlTransfer(0x40, AOA_SEND_STRING, 0, index, data, data.length, 2000);
        if (r < 0) {
            onNote("AOA 문자열[" + index + "] \"" + value + "\" 전송 실패");
        } else {
            onNote("AOA 문자열[" + index + "] \"" + value + "\" 전송 (" + data.length + "바이트)");
        }
    }

    private void scanForAccessory(int attempt) {
        if (!running) {
            return;
        }
        aoaTries = attempt;
        for (UsbDevice dev : usb.getDeviceList().values()) {
            if (isAoaAccessory(dev)) {
                onNote("액세서리로 재열거됨: " + describe(dev));
                openBulk(dev);
                return;
            }
        }
        if (attempt >= 20) {
            setStatus("상대 폰이 액세서리로 바뀌지 않았습니다");
            return;
        }
        main.postDelayed(() -> scanForAccessory(attempt + 1), 250);
    }

    private void openBulk(UsbDevice dev) {
        if (!usb.hasPermission(dev)) {
            requestPermission(dev, null);
            return;
        }
        UsbDeviceConnection conn = usb.openDevice(dev);
        if (conn == null) {
            onNote("액세서리 기기를 열 수 없습니다");
            return;
        }
        for (int i = 0; i < dev.getInterfaceCount(); i++) {
            UsbInterface intf = dev.getInterface(i);
            UsbEndpoint in = null;
            UsbEndpoint out = null;
            for (int j = 0; j < intf.getEndpointCount(); j++) {
                UsbEndpoint ep = intf.getEndpoint(j);
                if (ep.getType() != UsbConstants.USB_ENDPOINT_XFER_BULK) {
                    continue;
                }
                if (ep.getDirection() == UsbConstants.USB_DIR_IN) {
                    in = ep;
                } else {
                    out = ep;
                }
            }
            if (in != null && out != null) {
                if (!conn.claimInterface(intf, true)) {
                    onNote("USB 인터페이스를 점유하지 못했습니다");
                    conn.close();
                    return;
                }
                startPumps(new BulkChan(conn, in, out), "USB Host 로 연결됨");
                return;
            }
        }
        conn.close();
        onNote("BULK IN/OUT 엔드포인트를 찾지 못했습니다");
    }

    private void openAccessory(UsbAccessory acc) {
        if (chan != null) {
            return;
        }
        if (!usb.hasPermission(acc)) {
            onNote("액세서리 권한을 요청합니다");
            requestPermission(null, acc);
            return;
        }
        ParcelFileDescriptor pfd;
        try {
            pfd = usb.openAccessory(acc);
        } catch (Exception e) {
            onNote("액세서리 열기 실패: " + e);
            return;
        }
        if (pfd == null) {
            onNote("액세서리를 열 수 없습니다");
            return;
        }
        try {
            FileInputStream fis = new FileInputStream(pfd.getFileDescriptor());
            FileOutputStream fos = new FileOutputStream(pfd.getFileDescriptor());
            String name = acc.getModel() != null ? acc.getModel() : "RustUsbNet";
            startPumps(new AccChan(pfd, fis, fos), "USB 장치(액세서리)로 연결됨 (" + name + ")");
        } catch (Exception e) {
            onNote("액세서리 스트림 열기 실패: " + e);
            closeQuietly(pfd);
        }
    }

    private void requestPermission(UsbDevice dev, UsbAccessory acc) {
        int flags = PendingIntent.FLAG_UPDATE_CURRENT;
        if (Build.VERSION.SDK_INT >= 31) {
            flags |= PendingIntent.FLAG_MUTABLE;
        }
        Intent i = new Intent(ACTION_PERMISSION);
        i.setPackage(ctx.getPackageName());
        PendingIntent pi = PendingIntent.getBroadcast(ctx, 0, i, flags);
        try {
            if (dev != null) {
                usb.requestPermission(dev, pi);
            } else if (acc != null) {
                usb.requestPermission(acc, pi);
            }
        } catch (Exception e) {
            onNote("권한 요청 실패: " + e);
        }
    }

    // --- 바이트 펌프 -------------------------------------------------------

    private void startPumps(UsbChan c, String how) {
        chan = c;
        linkName = how;
        onNote(how);
        listener.onUsbUp(how);

        Thread in = new Thread(() -> {
            byte[] buf = new byte[16384];
            try {
                while (running && chan == c) {
                    int n = c.read(buf, buf.length);
                    if (n < 0) {
                        continue; // 타임아웃: 계속 기다린다
                    }
                    if (n == 0) {
                        break;
                    }
                    OutputStream out = toNative;
                    if (out == null) {
                        break;
                    }
                    out.write(buf, 0, n);
                    out.flush();
                }
                if (running && chan == c) {
                    down("USB 수신 스트림이 닫혔습니다");
                }
            } catch (IOException e) {
                if (running && chan == c) {
                    down("USB 수신 중단: " + e.getMessage());
                }
            }
        }, "usbnet-usb-in");

        Thread out = new Thread(() -> {
            byte[] buf = new byte[16384];
            try {
                while (running && chan == c) {
                    InputStream src = fromNative;
                    if (src == null) {
                        break;
                    }
                    int n = src.read(buf);
                    if (n <= 0) {
                        break;
                    }
                    c.write(buf, 0, n);
                }
            } catch (IOException e) {
                if (running && chan == c) {
                    down("USB 송신 중단: " + e.getMessage());
                }
            }
        }, "usbnet-usb-out");

        pumpIn = in;
        pumpOut = out;
        in.start();
        out.start();
        setStatus(how);
    }

    private void down(String reason) {
        if (chan != null) {
            UsbChan c = chan;
            chan = null;
            c.close();
        }
        linkName = "";
        onNote(reason);
        listener.onUsbDown(reason);
    }

    private void onNote(String line) {
        AppLog.add(line);
        listener.onNote(line);
    }

    private void setStatus(String text) {
        AppLog.add(text);
        listener.onNote(text);
    }

    private void readLog(InputStream in) {
        Thread t = new Thread(() -> {
            byte[] buf = new byte[4096];
            StringBuilder sb = new StringBuilder();
            try {
                int n;
                while ((n = in.read(buf)) > 0) {
                    for (int i = 0; i < n; i++) {
                        char c = (char) (buf[i] & 0xFF);
                        if (c == '\n') {
                            if (sb.length() > 0) {
                                AppLog.add(sb.toString());
                                sb.setLength(0);
                            }
                        } else if (sb.length() < 500) {
                            sb.append(c);
                        }
                    }
                }
            } catch (IOException ignored) {
            }
        }, "usbnet-log");
        t.setDaemon(true);
        t.start();
    }

    @SuppressWarnings("deprecation")
    private static UsbDevice deviceOf(Intent intent) {
        return intent.getParcelableExtra(UsbManager.EXTRA_DEVICE);
    }

    @SuppressWarnings("deprecation")
    private static UsbAccessory accessoryOf(Intent intent) {
        return intent.getParcelableExtra(UsbManager.EXTRA_ACCESSORY);
    }

    private static String describe(UsbDevice dev) {
        if (dev == null) {
            return "없음";
        }
        return String.format("%04X:%04X", dev.getVendorId(), dev.getProductId());
    }

    private static String versionText() {
        try {
            int v = Native.version();
            return (v / 10000) + "." + ((v / 100) % 100) + "." + (v % 100);
        } catch (Throwable t) {
            return "?";
        }
    }

    private static void closeQuietly(java.io.Closeable c) {
        if (c == null) {
            return;
        }
        try {
            c.close();
        } catch (IOException ignored) {
        }
    }

    // --- 채널 구현 ---------------------------------------------------------

    private abstract static class UsbChan {
        /** 데이터가 있을 때만 돌아온다(타임아웃이면 -1). */
        abstract int read(byte[] buf, int len) throws IOException;

        abstract void write(byte[] buf, int off, int len) throws IOException;

        abstract void close();
    }

    /** Host 쪽: BULK 엔드포인트로 읽고 쓴다. */
    private static final class BulkChan extends UsbChan {
        private final UsbDeviceConnection conn;
        private final UsbEndpoint in;
        private final UsbEndpoint out;
        private volatile boolean closed;

        BulkChan(UsbDeviceConnection conn, UsbEndpoint in, UsbEndpoint out) {
            this.conn = conn;
            this.in = in;
            this.out = out;
        }

        @Override
        int read(byte[] buf, int len) {
            if (closed) {
                return 0;
            }
            int n = conn.bulkTransfer(in, buf, 0, len, 500);
            return n < 0 ? -1 : n;
        }

        @Override
        void write(byte[] buf, int off, int len) throws IOException {
            int sent = 0;
            int guard = 0;
            while (sent < len && !closed) {
                int n = conn.bulkTransfer(out, buf, off + sent, len - sent, 2000);
                if (n <= 0) {
                    guard++;
                    if (guard > 5) {
                        throw new IOException("bulk 전송 실패");
                    }
                    continue;
                }
                sent += n;
            }
        }

        @Override
        void close() {
            closed = true;
            try {
                conn.close();
            } catch (Exception ignored) {
            }
        }
    }

    /** Device(액세서리) 쪽: openAccessory 의 파일 스트림. */
    private static final class AccChan extends UsbChan {
        private final ParcelFileDescriptor pfd;
        private final FileInputStream fis;
        private final FileOutputStream fos;

        AccChan(ParcelFileDescriptor pfd, FileInputStream fis, FileOutputStream fos) {
            this.pfd = pfd;
            this.fis = fis;
            this.fos = fos;
        }

        @Override
        int read(byte[] buf, int len) throws IOException {
            int n = fis.read(buf, 0, len);
            // 파일 스트림은 EOF 에서 -1 을 준다. 우리 규약(0 = 끊김, -1 = 기다림)에 맞춘다.
            return n < 0 ? 0 : n;
        }

        @Override
        void write(byte[] buf, int off, int len) throws IOException {
            fos.write(buf, off, len);
            fos.flush();
        }

        @Override
        void close() {
            closeQuietly(fis);
            closeQuietly(fos);
            closeQuietly(pfd);
        }
    }
}
