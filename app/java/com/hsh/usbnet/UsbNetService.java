package com.hsh.usbnet;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.content.Intent;
import android.hardware.usb.UsbManager;
import android.net.VpnService;
import android.os.Build;
import android.os.ParcelFileDescriptor;

/**
 * 터널을 유지하는 포그라운드 서비스.
 *
 * <p>클라이언트(인터넷 받기) 역할일 때는 {@link VpnService} 로 TUN 을 열어 fd 를 Rust 코어에
 * 넘기고, 서버(인터넷 주기) 역할일 때는 VPN 없이 USB 중계만 한다. 두 경우 모두 같은
 * {@link UsbLink} 가 USB-C 파이프를 만든다.</p>
 */
public class UsbNetService extends VpnService implements UsbLink.Listener {

    public static final String ACTION_START = "com.hsh.usbnet.START";
    public static final String ACTION_STOP = "com.hsh.usbnet.STOP";
    public static final String EXTRA_ROLE = "role";

    public static final int ROLE_SERVER = 0;
    public static final int ROLE_CLIENT = 1;

    private static final String CHANNEL = "usbnet";
    private static final int NOTIF_ID = 4661;

    /** 화면이 읽는 상태(같은 프로세스). */
    public static volatile boolean running = false;
    public static volatile int mode = -1;
    public static volatile String usbStatus = "미연결";
    public static volatile String lastError = "";

    /** 화면이 USB 액세서리 연결을 알릴 때 쓰는 통로(같은 프로세스). */
    private static volatile UsbNetService instance;

    private UsbLink link;
    private ParcelFileDescriptor vpn;
    private int role = ROLE_SERVER;

    /** 액티비티에서 터널에 "USB 를 다시 찾아라"고 전달한다. */
    public static void connectUsb() {
        UsbNetService s = instance;
        if (s != null && s.link != null) {
            s.link.connect();
        }
    }

    @Override
    public void onCreate() {
        super.onCreate();
        instance = this;
        NotificationManager nm = (NotificationManager) getSystemService(NOTIFICATION_SERVICE);
        if (nm != null && Build.VERSION.SDK_INT >= 26) {
            NotificationChannel ch = new NotificationChannel(
                    CHANNEL, "USB 인터넷 터널", NotificationManager.IMPORTANCE_LOW);
            ch.setDescription("USB-C 로 인터넷을 주고받는 동안 표시됩니다");
            nm.createNotificationChannel(ch);
        }
        startForeground(NOTIF_ID, buildNotification("대기 중"));
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        String action = intent != null ? intent.getAction() : null;
        if (ACTION_STOP.equals(action)) {
            shutdown("사용자가 중지했습니다");
            stopSelf();
            return START_NOT_STICKY;
        }
        if (ACTION_START.equals(action)) {
            int r = intent.getIntExtra(EXTRA_ROLE, ROLE_SERVER);
            AppLog.clear();
            AppLog.add(r == ROLE_CLIENT ? "인터넷 받기 모드를 시작합니다" : "인터넷 주기 모드를 시작합니다");
            begin(r);
            return START_NOT_STICKY;
        }
        if (UsbManager.ACTION_USB_ACCESSORY_ATTACHED.equals(action)) {
            AppLog.add("USB 액세서리 연결 — 터널을 엽니다");
            if (link != null) {
                // 이미 도는 터널: 액세서리 스트림으로 바로 붙인다.
                link.connect();
            } else if (!running) {
                AppLog.add("모드를 고르면 이 USB-C 연결로 바로 시작합니다");
                updateNotification("USB-C 액세서리 연결됨 — 모드를 고르세요");
            }
            return START_NOT_STICKY;
        }
        // 시스템이 서비스를 다시 깨운 경우: 이미 실행 중이면 그대로 둔다.
        if (!running) {
            AppLog.add("서비스가 다시 시작되었습니다 — 모드를 선택하세요");
        }
        return START_NOT_STICKY;
    }

    private void begin(int newRole) {
        shutdown("모드 전환");
        role = newRole;
        mode = newRole;

        int tunFd = -1;
        if (newRole == ROLE_CLIENT) {
            vpn = establishVpn();
            if (vpn == null) {
                AppLog.add("VPN 을 열지 못했습니다 — 권한을 다시 확인하세요");
                mode = -1;
                updateNotification("VPN 열기 실패");
                return;
            }
            tunFd = vpn.getFd();
            AppLog.add("VPN TUN 열림 (10.66.0.2/24, DNS 8.8.8.8·1.1.1.1)");
        }

        link = new UsbLink(this, this);
        running = true;
        // 액세서리로 이미 붙어 있으면 begin() 안에서 connect() 가 바로 잡는다.
        link.begin(newRole, tunFd);
        AppLog.add("연결 순서 — " + UsbLink.ORDER_STEP1 + " → " + UsbLink.ORDER_STEP2);
        updateNotification((newRole == ROLE_CLIENT ? "인터넷 받는 중" : "인터넷 주는 중")
                + " — " + UsbLink.ORDER_STEP2);
    }

    private ParcelFileDescriptor establishVpn() {
        try {
            Builder b = new Builder();
            b.setSession("RustUsbNet");
            b.addAddress("10.66.0.2", 24);
            b.addDnsServer("8.8.8.8");
            b.addDnsServer("1.1.1.1");
            b.addRoute("0.0.0.0", 0);
            b.setMtu(1500);
            b.setBlocking(false);
            try {
                b.addDisallowedApplication(getPackageName());
            } catch (Exception ignored) {
                AppLog.add("이 앱 자신은 VPN 에서 제외하지 못했습니다");
            }
            return b.establish();
        } catch (Exception e) {
            AppLog.add("VPN 설정 실패: " + e);
            return null;
        }
    }

    private void shutdown(String why) {
        if (link != null) {
            link.stop();
            link = null;
        }
        try {
            Native.stop();
        } catch (Throwable ignored) {
            // 네이티브 라이브러리가 없어도 서비스는 조용히 정리한다.
        }
        if (vpn != null) {
            try {
                vpn.close();
            } catch (Exception ignored) {
            }
            vpn = null;
        }
        running = false;
        mode = -1;
        usbStatus = "미연결";
        if (why != null) {
            AppLog.add("중지: " + why);
        }
        updateNotification("중지됨");
    }

    @Override
    public void onRevoke() {
        AppLog.add("다른 앱이 VPN 을 가져갔습니다 — 터널을 닫습니다");
        shutdown("VPN 회수됨");
        stopSelf();
    }

    @Override
    public void onDestroy() {
        shutdown(null);
        instance = null;
        super.onDestroy();
    }

    // --- UsbLink.Listener -------------------------------------------------

    @Override
    public void onUsbUp(String how) {
        usbStatus = how;
        updateNotification(how);
    }

    @Override
    public void onUsbDown(String reason) {
        usbStatus = "미연결";
        lastError = reason;
        // 케이블은 그대로인데 끊긴 경우 UsbLink 가 1초 뒤 스스로 다시 붙는다.
        updateNotification("USB 연결 끊김 — 자동 재연결 중 · " + UsbLink.ORDER_STEP2);
    }

    @Override
    public void onNote(String line) {
        // AppLog 는 UsbLink 가 직접 채운다.
    }

    // --- 알림 --------------------------------------------------------------

    private Notification buildNotification(String text) {
        Intent open = new Intent(this, MainActivity.class);
        open.setFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP);
        int flags = PendingIntent.FLAG_UPDATE_CURRENT;
        if (Build.VERSION.SDK_INT >= 31) {
            flags |= PendingIntent.FLAG_IMMUTABLE;
        }
        PendingIntent pi = PendingIntent.getActivity(this, 0, open, flags);
        Notification.Builder b = new Notification.Builder(this, CHANNEL);
        b.setContentTitle("USB 인터넷")
                .setContentText(text)
                .setSmallIcon(android.R.drawable.stat_sys_data_bluetooth)
                .setContentIntent(pi)
                .setOngoing(true)
                .setShowWhen(false);
        return b.build();
    }

    private void updateNotification(String text) {
        NotificationManager nm = (NotificationManager) getSystemService(NOTIFICATION_SERVICE);
        if (nm != null) {
            nm.notify(NOTIF_ID, buildNotification(text));
        }
    }
}
