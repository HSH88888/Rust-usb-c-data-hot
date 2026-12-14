package com.hsh.usbnet;

import android.app.Activity;
import android.content.Intent;
import android.graphics.Typeface;
import android.graphics.drawable.GradientDrawable;
import android.hardware.usb.UsbManager;
import android.net.VpnService;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.util.TypedValue;
import android.view.Gravity;
import android.view.View;
import android.widget.Button;
import android.widget.LinearLayout;
import android.widget.ScrollView;
import android.widget.TextView;

/** 한 화면: USB 상태, 모드, 송수신량, 연결 수, 로그. (레이아웃 XML 없이 코드로 그린다) */
public class MainActivity extends Activity {

    private static final int REQ_VPN = 1001;

    private static final int BG = 0xFF0B0F14;
    private static final int CARD = 0xFF141C24;
    private static final int LINE = 0xFF223040;
    private static final int TEXT = 0xFFE6F0F6;
    private static final int DIM = 0xFF8FA3B0;
    private static final int GREEN = 0xFF4ADE80;
    private static final int BLUE = 0xFF60A5FA;
    private static final int AMBER = 0xFFFBBF24;
    private static final int RED = 0xFFF87171;

    private TextView usbValue;
    private TextView modeValue;
    private TextView peerValue;
    private TextView rxValue;
    private TextView txValue;
    private TextView connValue;
    private TextView rttValue;
    private TextView statusPill;
    private TextView orderStep1;
    private TextView orderStep2;
    private TextView logView;
    private ScrollView logScroll;

    private boolean nativeOk = true;

    private long lastRx = -1;
    private long lastTx = -1;
    private long lastAt = 0;
    private int lastLog = -1;
    private double rxSpeed = 0;
    private double txSpeed = 0;

    private final Handler handler = new Handler(Looper.getMainLooper());
    private final Runnable tick = new Runnable() {
        @Override
        public void run() {
            refresh();
            handler.postDelayed(this, 500);
        }
    };

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        setContentView(buildUi());
        try {
            Native.version();
        } catch (Throwable t) {
            nativeOk = false;
            AppLog.add("네이티브 라이브러리를 불러오지 못했습니다: " + t);
        }
        handleIntent(getIntent());
    }

    @Override
    protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        handleIntent(intent);
    }

    @Override
    protected void onResume() {
        super.onResume();
        handler.removeCallbacks(tick);
        handler.post(tick);
    }

    @Override
    protected void onPause() {
        super.onPause();
        handler.removeCallbacks(tick);
    }

    /** 액세서리로 연결되면 시스템이 이 화면을 띄운다 — 실행 중인 터널에 알려 준다. */
    private void handleIntent(Intent intent) {
        if (intent == null) {
            return;
        }
        if (UsbManager.ACTION_USB_ACCESSORY_ATTACHED.equals(intent.getAction())) {
            AppLog.add("USB-C 액세서리로 이 폰이 연결되었습니다");
            if (UsbNetService.running) {
                try {
                    Intent fwd = new Intent(this, UsbNetService.class);
                    fwd.setAction(UsbManager.ACTION_USB_ACCESSORY_ATTACHED);
                    startService(fwd);
                } catch (Exception e) {
                    // 서비스에 알리지 못해도 아래 connectUsb() 가 직접 붙인다.
                    AppLog.add("서비스에 액세서리 연결을 전달하지 못했습니다: " + e);
                }
                UsbNetService.connectUsb();
            } else {
                AppLog.add("모드를 고르면 이 연결로 바로 시작합니다");
            }
        }
    }

    // --- 화면 -------------------------------------------------------------

    private View buildUi() {
        LinearLayout root = new LinearLayout(this);
        root.setOrientation(LinearLayout.VERTICAL);
        root.setBackgroundColor(BG);
        root.setPadding(dp(16), dp(18), dp(16), dp(10));

        TextView title = textView("USB 인터넷", 26, TEXT, true);
        root.addView(title);

        TextView sub = textView("USB-C 케이블로 두 폰을 잇는 순수 Rust 인터넷 공유", 12, DIM, false);
        sub.setPadding(0, dp(2), 0, dp(12));
        root.addView(sub);

        statusPill = textView("●  대기 중", 15, GREEN, true);
        statusPill.setGravity(Gravity.CENTER);
        statusPill.setPadding(dp(12), dp(10), dp(12), dp(10));
        statusPill.setBackground(roundRect(CARD, dp(10), LINE));
        root.addView(statusPill, matchWidth(dp(8), dp(8), dp(8), dp(10)));

        // 연결 순서 — 지금 해야 할 단계를 색으로 보여 준다(① 모드 선택 → ② 케이블).
        LinearLayout order = new LinearLayout(this);
        order.setOrientation(LinearLayout.VERTICAL);
        order.setBackground(roundRect(CARD, dp(10), LINE));
        order.setPadding(dp(14), dp(10), dp(14), dp(10));
        TextView orderTitle = textView("연결 순서", 11, DIM, true);
        order.addView(orderTitle);
        orderStep1 = textView(UsbLink.ORDER_STEP1, 13, AMBER, true);
        orderStep1.setPadding(0, dp(4), 0, dp(3));
        orderStep2 = textView(UsbLink.ORDER_STEP2, 13, DIM, true);
        order.addView(orderStep1);
        order.addView(orderStep2);
        root.addView(order, matchWidth(dp(2), dp(2), dp(2), dp(2)));

        LinearLayout card = new LinearLayout(this);
        card.setOrientation(LinearLayout.VERTICAL);
        card.setBackground(roundRect(CARD, dp(12), LINE));
        card.setPadding(dp(14), dp(12), dp(14), dp(12));
        usbValue = addRow(card, "USB 연결");
        modeValue = addRow(card, "현재 모드");
        peerValue = addRow(card, "상대 폰");
        rxValue = addRow(card, "받은 양");
        txValue = addRow(card, "보낸 양");
        connValue = addRow(card, "활성 연결");
        rttValue = addRow(card, "왕복 지연");
        root.addView(card, matchWidth(dp(2), dp(2), dp(2), dp(2)));

        LinearLayout buttons = new LinearLayout(this);
        buttons.setOrientation(LinearLayout.HORIZONTAL);
        buttons.setPadding(0, dp(10), 0, dp(6));

        Button give = button("인터넷 주기", GREEN, 0xFF07240F);
        give.setOnClickListener(v -> startMode(UsbNetService.ROLE_SERVER));
        Button take = button("인터넷 받기", BLUE, 0xFF071C33);
        take.setOnClickListener(v -> startMode(UsbNetService.ROLE_CLIENT));
        Button stop = button("중지", 0xFF2A3542, TEXT);
        stop.setOnClickListener(v -> stopTunnel());

        buttons.addView(give, weight());
        buttons.addView(take, weight());
        buttons.addView(stop, weight());
        root.addView(buttons);

        TextView logTitle = textView("상태 로그", 12, DIM, true);
        logTitle.setPadding(0, dp(6), 0, dp(4));
        root.addView(logTitle);

        logView = textView("", 11, 0xFFB6C7D3, false);
        logView.setTypeface(Typeface.MONOSPACE);
        logView.setTextIsSelectable(true);
        logScroll = new ScrollView(this);
        logScroll.setBackground(roundRect(CARD, dp(10), LINE));
        logScroll.setPadding(dp(10), dp(8), dp(10), dp(8));
        logScroll.addView(logView);
        LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT, 0, 1f);
        root.addView(logScroll, lp);

        return root;
    }

    private TextView addRow(LinearLayout parent, String label) {
        LinearLayout row = new LinearLayout(this);
        row.setOrientation(LinearLayout.HORIZONTAL);
        row.setPadding(0, dp(4), 0, dp(4));
        TextView l = textView(label, 13, DIM, false);
        l.setLayoutParams(new LinearLayout.LayoutParams(0,
                LinearLayout.LayoutParams.WRAP_CONTENT, 1f));
        TextView v = textView("-", 13, TEXT, true);
        v.setTypeface(Typeface.MONOSPACE);
        v.setGravity(Gravity.END);
        v.setLayoutParams(new LinearLayout.LayoutParams(0,
                LinearLayout.LayoutParams.WRAP_CONTENT, 1.6f));
        row.addView(l);
        row.addView(v);
        parent.addView(row);
        return v;
    }

    private Button button(String label, int fill, int ink) {
        Button b = new Button(this);
        b.setText(label);
        b.setAllCaps(false);
        b.setTextSize(TypedValue.COMPLEX_UNIT_SP, 14);
        b.setTextColor(ink);
        b.setTypeface(Typeface.DEFAULT_BOLD);
        b.setBackground(roundRect(fill, dp(10), fill));
        b.setPadding(dp(6), dp(12), dp(6), dp(12));
        LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(0,
                LinearLayout.LayoutParams.WRAP_CONTENT, 1f);
        lp.setMargins(dp(3), 0, dp(3), 0);
        b.setLayoutParams(lp);
        return b;
    }

    private LinearLayout.LayoutParams weight() {
        LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(0,
                LinearLayout.LayoutParams.WRAP_CONTENT, 1f);
        lp.setMargins(dp(3), 0, dp(3), 0);
        return lp;
    }

    private LinearLayout.LayoutParams matchWidth(int l, int t, int r, int b) {
        LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT,
                LinearLayout.LayoutParams.WRAP_CONTENT);
        lp.setMargins(l, t, r, b);
        return lp;
    }

    private TextView textView(String s, float size, int color, boolean bold) {
        TextView t = new TextView(this);
        t.setText(s);
        t.setTextSize(TypedValue.COMPLEX_UNIT_SP, size);
        t.setTextColor(color);
        if (bold) {
            t.setTypeface(Typeface.DEFAULT_BOLD);
        }
        return t;
    }

    private GradientDrawable roundRect(int fill, int radius, int stroke) {
        GradientDrawable d = new GradientDrawable();
        d.setColor(fill);
        d.setCornerRadius(radius);
        d.setStroke(Math.max(1, dp(1)), stroke);
        return d;
    }

    private int dp(int v) {
        return Math.round(getResources().getDisplayMetrics().density * v);
    }

    // --- 동작 -------------------------------------------------------------

    private void startMode(int role) {
        if (role == UsbNetService.ROLE_CLIENT) {
            Intent prepare = VpnService.prepare(this);
            if (prepare != null) {
                try {
                    startActivityForResult(prepare, REQ_VPN);
                    return;
                } catch (Exception e) {
                    AppLog.add("VPN 동의 화면을 열지 못했습니다: " + e);
                    return;
                }
            }
        }
        launch(role);
    }

    private void launch(int role) {
        if (android.os.Build.VERSION.SDK_INT >= 33
                && checkSelfPermission("android.permission.POST_NOTIFICATIONS")
                        != android.content.pm.PackageManager.PERMISSION_GRANTED) {
            requestPermissions(new String[] {"android.permission.POST_NOTIFICATIONS"}, 77);
        }
        Intent i = new Intent(this, UsbNetService.class);
        i.setAction(UsbNetService.ACTION_START);
        i.putExtra(UsbNetService.EXTRA_ROLE, role);
        try {
            if (android.os.Build.VERSION.SDK_INT >= 26) {
                startForegroundService(i);
            } else {
                startService(i);
            }
        } catch (Exception e) {
            AppLog.add("서비스를 시작하지 못했습니다: " + e);
        }
    }

    private void stopTunnel() {
        Intent i = new Intent(this, UsbNetService.class);
        i.setAction(UsbNetService.ACTION_STOP);
        try {
            startService(i);
        } catch (Exception e) {
            AppLog.add("중지 요청 실패: " + e);
        }
    }

    @Override
    protected void onActivityResult(int requestCode, int resultCode, Intent data) {
        super.onActivityResult(requestCode, resultCode, data);
        if (requestCode == REQ_VPN) {
            if (resultCode == RESULT_OK) {
                launch(UsbNetService.ROLE_CLIENT);
            } else {
                AppLog.add("VPN 동의가 취소되었습니다");
            }
        }
    }

    // --- 갱신 -------------------------------------------------------------

    private void refresh() {
        boolean running = UsbNetService.running;
        int mode = UsbNetService.mode;
        boolean linked = running && !"미연결".equals(UsbNetService.usbStatus);

        // 연결 순서 — 지금 해야 할 단계만 밝게.
        if (!running) {
            orderStep1.setTextColor(AMBER);
            orderStep2.setTextColor(DIM);
        } else if (!linked) {
            orderStep1.setTextColor(GREEN);
            orderStep2.setTextColor(AMBER);
        } else {
            orderStep1.setTextColor(GREEN);
            orderStep2.setTextColor(GREEN);
        }

        if (!running) {
            statusPill.setText("●  대기 중 — " + UsbLink.ORDER_STEP1);
            statusPill.setTextColor(DIM);
        } else if (linked) {
            statusPill.setText("●  " + UsbNetService.usbStatus);
            statusPill.setTextColor(GREEN);
        } else if (mode == UsbNetService.ROLE_CLIENT) {
            statusPill.setText("●  인터넷 받는 중 · " + UsbLink.ORDER_STEP2 + " 하세요");
            statusPill.setTextColor(AMBER);
        } else {
            statusPill.setText("●  인터넷 주는 중 · " + UsbLink.ORDER_STEP2 + " 하세요");
            statusPill.setTextColor(AMBER);
        }

        usbValue.setText(running ? UsbNetService.usbStatus : "미연결");
        modeValue.setText(mode == UsbNetService.ROLE_CLIENT
                ? "인터넷 받기 (VPN)"
                : mode == UsbNetService.ROLE_SERVER ? "인터넷 주기 (중계)" : "없음");

        int peer = nativeOk ? Native.peerRole() : 255;
        peerValue.setText(peer == 0 ? "주는 폰과 연결됨"
                : peer == 1 ? "받는 폰과 연결됨" : "확인 안 됨");

        long rx = running && nativeOk ? Native.rxBytes() : 0;
        long tx = running && nativeOk ? Native.txBytes() : 0;
        long now = System.currentTimeMillis();
        if (lastRx >= 0 && now > lastAt) {
            double dt = (now - lastAt) / 1000.0;
            double nrx = Math.max(0, rx - lastRx) / dt;
            double ntx = Math.max(0, tx - lastTx) / dt;
            // 너무 튀지 않게 부드럽게
            rxSpeed = rxSpeed * 0.5 + nrx * 0.5;
            txSpeed = txSpeed * 0.5 + ntx * 0.5;
        }
        lastRx = rx;
        lastTx = tx;
        lastAt = now;

        rxValue.setText(size(rx) + "   " + speed(rxSpeed));
        txValue.setText(size(tx) + "   " + speed(txSpeed));
        connValue.setText(running && nativeOk ? String.valueOf(Native.conns()) : "0");
        int rtt = nativeOk ? Native.rttMs() : 0;
        rttValue.setText(running && rtt > 0 ? rtt + " ms" : "-");

        int added = AppLog.added();
        if (added != lastLog) {
            lastLog = added;
            String[] lines = AppLog.snapshot();
            StringBuilder sb = new StringBuilder();
            int from = Math.max(0, lines.length - 150);
            for (int i = from; i < lines.length; i++) {
                sb.append(lines[i]).append('\n');
            }
            logView.setText(sb.toString());
            logScroll.post(() -> logScroll.fullScroll(View.FOCUS_DOWN));
        }
    }

    private static String size(long bytes) {
        if (bytes < 1024) {
            return bytes + " B";
        }
        if (bytes < 1024 * 1024) {
            return String.format(java.util.Locale.US, "%.1f KB", bytes / 1024.0);
        }
        return String.format(java.util.Locale.US, "%.2f MB", bytes / (1024.0 * 1024.0));
    }

    private static String speed(double bps) {
        if (bps < 1) {
            return "0 B/s";
        }
        if (bps < 1024) {
            return String.format(java.util.Locale.US, "%.0f B/s", bps);
        }
        if (bps < 1024 * 1024) {
            return String.format(java.util.Locale.US, "%.1f KB/s", bps / 1024.0);
        }
        return String.format(java.util.Locale.US, "%.2f MB/s", bps / (1024.0 * 1024.0));
    }
}
