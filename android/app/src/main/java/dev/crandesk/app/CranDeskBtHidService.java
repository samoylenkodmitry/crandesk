package dev.crandesk.app;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.bluetooth.BluetoothAdapter;
import android.bluetooth.BluetoothDevice;
import android.bluetooth.BluetoothHidDevice;
import android.bluetooth.BluetoothHidDeviceAppSdpSettings;
import android.bluetooth.BluetoothProfile;
import android.content.Context;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.content.pm.ServiceInfo;
import android.os.Build;
import android.os.IBinder;
import android.util.Log;

import java.net.DatagramPacket;
import java.net.DatagramSocket;
import java.net.InetSocketAddress;
import java.nio.charset.StandardCharsets;
import java.util.Arrays;
import java.util.List;
import java.util.concurrent.Executor;
import java.util.concurrent.Executors;

/**
 * Zero-root, zero-sudo Android 9+ (API 28+) Bluetooth HID bridge for stock iOS remote control.
 *
 * <p>Registers this Android device as a standard Bluetooth HID Combo Mouse + Keyboard + Consumer
 * Control peripheral via {@link BluetoothHidDevice}, listens on LAN UDP port 9971 ({@code CRHD}),
 * and translates CranDesk input packets via Rust {@code crandesk-bt-hid} into live HID reports
 * sent directly to a paired iPhone/iPad (with AssistiveTouch enabled) at sub-10 ms latency.
 */
public final class CranDeskBtHidService extends Service {
    private static final String TAG = "CranDeskBtHid";
    private static final String CHANNEL_ID = "crandesk_bt_hid";
    private static final int NOTIF_ID = 9971;
    private static final int HID_UDP_PORT = 9971;

    public static final String ACTION_START = "dev.crandesk.app.ACTION_START_BT_HID";
    public static final String ACTION_STOP = "dev.crandesk.app.ACTION_STOP_BT_HID";

    private static final byte[] HID_MAGIC = new byte[] { 'C', 'R', 'H', 'D' };
    private static final byte KIND_HID_QUERY = 1;
    private static final byte KIND_HID_ANSWER = 2;

    // Exact match of `crandesk_bt_hid::COMBO_HID_REPORT_DESCRIPTOR`.
    private static final byte[] COMBO_HID_DESCRIPTOR = new byte[] {
            // Report ID 1: Keyboard
            0x05, 0x01, 0x09, 0x06, (byte) 0xA1, 0x01, (byte) 0x85, 0x01,
            0x05, 0x07, 0x19, (byte) 0xE0, 0x29, (byte) 0xE7, 0x15, 0x00,
            0x25, 0x01, 0x75, 0x01, (byte) 0x95, 0x08, (byte) 0x81, 0x02,
            (byte) 0x95, 0x01, 0x75, 0x08, (byte) 0x81, 0x01, (byte) 0x95, 0x06,
            0x75, 0x08, 0x15, 0x00, 0x25, 0x65, 0x05, 0x07,
            0x19, 0x00, 0x29, 0x65, (byte) 0x81, 0x00, (byte) 0xC0,
            // Report ID 2: Relative Mouse + Vertical/Horizontal Scroll
            0x05, 0x01, 0x09, 0x02, (byte) 0xA1, 0x01, (byte) 0x85, 0x02,
            0x09, 0x01, (byte) 0xA1, 0x00, 0x05, 0x09, 0x19, 0x01,
            0x29, 0x05, 0x15, 0x00, 0x25, 0x01, (byte) 0x95, 0x05,
            0x75, 0x01, (byte) 0x81, 0x02, (byte) 0x95, 0x01, 0x75, 0x03,
            (byte) 0x81, 0x01, 0x05, 0x01, 0x09, 0x30, 0x09, 0x31,
            0x09, 0x38, 0x15, (byte) 0x81, 0x25, 0x7F, 0x75, 0x08,
            (byte) 0x95, 0x03, (byte) 0x81, 0x06, 0x05, 0x0C, 0x0A, 0x38,
            0x02, (byte) 0x95, 0x01, (byte) 0x81, 0x06, (byte) 0xC0, (byte) 0xC0,
            // Report ID 3: Consumer Control (Home / Back)
            0x05, 0x0C, 0x09, 0x01, (byte) 0xA1, 0x01, (byte) 0x85, 0x03,
            0x19, 0x00, 0x2A, (byte) 0xFF, 0x03, 0x15, 0x00, 0x26,
            (byte) 0xFF, 0x03, 0x75, 0x10, (byte) 0x95, 0x01, (byte) 0x81, 0x00,
            (byte) 0xC0
    };

    private static volatile boolean running;

    private final Executor btExec = Executors.newSingleThreadExecutor();
    private BluetoothAdapter btAdapter;
    private BluetoothHidDevice hidDevice;
    private volatile BluetoothDevice connectedHost;
    private volatile DatagramSocket udpSocket;
    private Thread udpThread;

    public static boolean isRunning() {
        return running;
    }

    public static boolean hasBluetoothPermission(Context context) {
        if (Build.VERSION.SDK_INT < 28) {
            return false;
        }
        if (Build.VERSION.SDK_INT >= 31) {
            return context.checkSelfPermission(android.Manifest.permission.BLUETOOTH_CONNECT)
                    == PackageManager.PERMISSION_GRANTED;
        }
        return true;
    }

    public static void start(Context context) {
        Intent i = new Intent(context, CranDeskBtHidService.class);
        i.setAction(ACTION_START);
        if (Build.VERSION.SDK_INT >= 26) {
            context.startForegroundService(i);
        } else {
            context.startService(i);
        }
    }

    public static void stop(Context context) {
        Intent i = new Intent(context, CranDeskBtHidService.class);
        i.setAction(ACTION_STOP);
        context.startService(i);
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        if (intent == null || ACTION_STOP.equals(intent.getAction())) {
            stopEverything();
            stopSelf();
            return START_NOT_STICKY;
        }
        if (ACTION_START.equals(intent.getAction())) {
            if (Build.VERSION.SDK_INT < 28 || !hasBluetoothPermission(this)) {
                Log.w(TAG, "Bluetooth HID requires API 28+ and BLUETOOTH_CONNECT permission");
                stopSelf();
                return START_NOT_STICKY;
            }
            startForegroundNotif("Listening on UDP :9971 — pair this phone in iPhone Bluetooth");
            startBridge();
        }
        return START_NOT_STICKY;
    }

    @Override
    public void onDestroy() {
        stopEverything();
        super.onDestroy();
    }

    private void startForegroundNotif(String text) {
        NotificationManager nm = (NotificationManager) getSystemService(NOTIFICATION_SERVICE);
        if (Build.VERSION.SDK_INT >= 26 && nm != null) {
            NotificationChannel ch = new NotificationChannel(
                    CHANNEL_ID, "CranDesk iOS Bluetooth HID Bridge", NotificationManager.IMPORTANCE_LOW);
            nm.createNotificationChannel(ch);
        }
        Intent stopIntent = new Intent(this, CranDeskBtHidService.class);
        stopIntent.setAction(ACTION_STOP);
        int piFlags = Build.VERSION.SDK_INT >= 23
                ? (PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_IMMUTABLE)
                : PendingIntent.FLAG_UPDATE_CURRENT;
        PendingIntent stopPi = PendingIntent.getService(this, 2, stopIntent, piFlags);

        Notification.Builder nb = Build.VERSION.SDK_INT >= 26
                ? new Notification.Builder(this, CHANNEL_ID)
                : new Notification.Builder(this);
        Notification notif = nb
                .setContentTitle("CranDesk Bluetooth HID Bridge")
                .setContentText(text)
                .setSmallIcon(android.R.drawable.stat_sys_data_bluetooth)
                .addAction(new Notification.Action.Builder(
                        android.R.drawable.ic_menu_close_clear_cancel, "Stop", stopPi).build())
                .setOngoing(true)
                .build();
        if (Build.VERSION.SDK_INT >= 34) {
            startForeground(NOTIF_ID, notif, ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE);
        } else {
            startForeground(NOTIF_ID, notif);
        }
    }

    @SuppressWarnings("MissingPermission")
    private void startBridge() {
        stopEverything();
        if (Build.VERSION.SDK_INT < 28) {
            stopSelf();
            return;
        }
        if (!CranDeskHostBridge.ensureNativeLoaded(getApplicationInfo().sourceDir)) {
            stopSelf();
            return;
        }
        btAdapter = BluetoothAdapter.getDefaultAdapter();
        if (btAdapter == null || !btAdapter.isEnabled()) {
            Log.e(TAG, "Bluetooth adapter unavailable or disabled");
            stopSelf();
            return;
        }

        running = true;
        CranDeskHostBridge.nativeNotifyStateChanged();
        startUdpListener();

        btAdapter.getProfileProxy(this, new BluetoothProfile.ServiceListener() {
            @Override
            public void onServiceConnected(int profile, BluetoothProfile proxy) {
                if (profile != BluetoothProfile.HID_DEVICE || !running) {
                    return;
                }
                hidDevice = (BluetoothHidDevice) proxy;
                BluetoothHidDeviceAppSdpSettings sdp = new BluetoothHidDeviceAppSdpSettings(
                        "CranDesk HID",
                        "CranDesk Bluetooth Mouse & Keyboard",
                        "CranDesk",
                        BluetoothHidDevice.SUBCLASS1_COMBO,
                        COMBO_HID_DESCRIPTOR);
                boolean reg = hidDevice.registerApp(sdp, null, null, btExec, new BluetoothHidDevice.Callback() {
                    @Override
                    public void onAppStatusChanged(BluetoothDevice pluggedDevice, boolean registered) {
                        Log.i(TAG, "BluetoothHidDevice registered=" + registered
                                + " plugged=" + pluggedDevice);
                        if (registered && pluggedDevice != null && hidDevice != null) {
                            hidDevice.connect(pluggedDevice);
                        }
                    }

                    @Override
                    public void onConnectionStateChanged(BluetoothDevice device, int state) {
                        Log.i(TAG, "BT HID connection state=" + state + " device=" + device);
                        if (state == BluetoothProfile.STATE_CONNECTED) {
                            connectedHost = device;
                            String label = device != null && device.getName() != null
                                    ? device.getName() : "iOS device";
                            startForegroundNotif("Connected to " + label + " — iOS control active");
                        } else if (state == BluetoothProfile.STATE_DISCONNECTED) {
                            if (connectedHost != null && connectedHost.equals(device)) {
                                connectedHost = null;
                            }
                            startForegroundNotif("Waiting for iPhone Bluetooth connection...");
                        }
                    }

                    @Override
                    public void onGetReport(BluetoothDevice device, byte type, byte id, int bufferSize) {
                        BluetoothHidDevice hd = hidDevice;
                        if (hd == null) {
                            return;
                        }
                        byte[] empty = id == 1 ? new byte[8] : (id == 2 ? new byte[5] : new byte[2]);
                        hd.replyReport(device, type, id, empty);
                    }

                    @Override
                    public void onSetProtocol(BluetoothDevice device, byte protocol) {
                        BluetoothHidDevice hd = hidDevice;
                        if (hd != null) {
                            hd.reportError(device, BluetoothHidDevice.ERROR_RSP_SUCCESS);
                        }
                    }
                });
                Log.i(TAG, "registerApp returned " + reg);
                List<BluetoothDevice> connected = hidDevice.getConnectedDevices();
                if (connected != null && !connected.isEmpty()) {
                    connectedHost = connected.get(0);
                }
            }

            @Override
            public void onServiceDisconnected(int profile) {
                if (profile == BluetoothProfile.HID_DEVICE) {
                    connectedHost = null;
                    hidDevice = null;
                }
            }
        }, BluetoothProfile.HID_DEVICE);
    }

    @SuppressWarnings("MissingPermission")
    private void startUdpListener() {
        udpThread = new Thread(() -> {
            try {
                DatagramSocket sock = new DatagramSocket(null);
                sock.setReuseAddress(true);
                sock.setBroadcast(true);
                sock.bind(new InetSocketAddress(HID_UDP_PORT));
                udpSocket = sock;
                Log.i(TAG, "CRHD UDP bridge listening on 0.0.0.0:" + HID_UDP_PORT);

                byte[] buf = new byte[1024];
                DatagramPacket dp = new DatagramPacket(buf, buf.length);
                byte[] answerName = "CranDesk-BT-HID".getBytes(StandardCharsets.UTF_8);
                byte[] answer = new byte[5 + answerName.length];
                System.arraycopy(HID_MAGIC, 0, answer, 0, 4);
                answer[4] = KIND_HID_ANSWER;
                System.arraycopy(answerName, 0, answer, 5, answerName.length);

                while (running && !sock.isClosed()) {
                    sock.receive(dp);
                    int n = dp.getLength();
                    if (n < 5 || buf[0] != HID_MAGIC[0] || buf[1] != HID_MAGIC[1]
                            || buf[2] != HID_MAGIC[2] || buf[3] != HID_MAGIC[3]) {
                        continue;
                    }
                    if (buf[4] == KIND_HID_QUERY) {
                        DatagramPacket reply = new DatagramPacket(
                                answer, answer.length, dp.getAddress(), dp.getPort());
                        sock.send(reply);
                        continue;
                    }
                    byte[] slice = Arrays.copyOf(buf, n);
                    byte[] packed = CranDeskHostBridge.nativeTranslateHidPacket(slice);
                    BluetoothHidDevice hd = hidDevice;
                    BluetoothDevice host = connectedHost;
                    if (packed == null || hd == null || host == null) {
                        continue;
                    }
                    int off = 0;
                    while (off + 2 <= packed.length) {
                        int reportId = packed[off] & 0xFF;
                        int rlen = packed[off + 1] & 0xFF;
                        off += 2;
                        if (off + rlen > packed.length) {
                            break;
                        }
                        byte[] payload = Arrays.copyOfRange(packed, off, off + rlen);
                        off += rlen;
                        hd.sendReport(host, reportId, payload);
                    }
                }
            } catch (Exception e) {
                if (running) {
                    Log.w(TAG, "CRHD UDP loop ended: " + e);
                }
            }
        }, "crandesk-bt-hid-udp");
        udpThread.start();
    }

    @SuppressWarnings("MissingPermission")
    private void stopEverything() {
        boolean wasRunning = running;
        running = false;
        DatagramSocket s = udpSocket;
        udpSocket = null;
        if (s != null) {
            try {
                s.close();
            } catch (Exception ignored) {
            }
        }
        connectedHost = null;
        if (Build.VERSION.SDK_INT >= 28 && hidDevice != null) {
            try {
                hidDevice.unregisterApp();
            } catch (Exception ignored) {
            }
            if (btAdapter != null) {
                try {
                    btAdapter.closeProfileProxy(BluetoothProfile.HID_DEVICE, hidDevice);
                } catch (Exception ignored) {
                }
            }
            hidDevice = null;
        }
        if (wasRunning && CranDeskHostBridge.ensureNativeLoaded(null)) {
            CranDeskHostBridge.nativeNotifyStateChanged();
        }
    }
}
