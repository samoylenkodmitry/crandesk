package dev.crandesk.app;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.Context;
import android.content.Intent;
import android.content.pm.ServiceInfo;
import android.hardware.display.DisplayManager;
import android.hardware.display.VirtualDisplay;
import android.media.projection.MediaProjection;
import android.media.projection.MediaProjectionManager;
import android.os.Build;
import android.os.Handler;
import android.os.IBinder;
import android.os.Looper;
import android.util.DisplayMetrics;
import android.util.Log;
import android.view.Display;
import android.view.Surface;
import android.view.WindowManager;

import java.io.File;

/**
 * Variant 1 (standalone in-app host, zero ADB/USB needed):
 * Captures the Android screen via {@code MediaProjection} + {@link CranDeskEncoder} and routes
 * remote input through {@link CranDeskAccessibilityService}.
 */
public final class CranDeskCaptureService extends Service {
    private static final String TAG = "CranDeskCaptureService";
    private static final String CHANNEL_ID = "crandesk_share";
    private static final int NOTIF_ID = 9970;

    public static final String ACTION_START = "dev.crandesk.app.ACTION_START_SHARE";
    public static final String ACTION_STOP = "dev.crandesk.app.ACTION_STOP_SHARE";
    public static final String EXTRA_RESULT_CODE = "result_code";
    public static final String EXTRA_RESULT_DATA = "result_data";

    private static volatile boolean running;

    private MediaProjection projection;
    private VirtualDisplay virtualDisplay;
    private CranDeskEncoder encoder;
    private DisplayManager displayManager;
    private DisplayManager.DisplayListener displayListener;
    private int currentDispW;
    private int currentDispH;
    private long lastMissingA11yWarnMs;

    public static boolean isRunning() {
        return running;
    }

    public static void stop(Context context) {
        Intent i = new Intent(context, CranDeskCaptureService.class);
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
            int resultCode = intent.getIntExtra(EXTRA_RESULT_CODE, 0);
            Intent resultData = intent.getParcelableExtra(EXTRA_RESULT_DATA);
            if (resultData == null) {
                stopSelf();
                return START_NOT_STICKY;
            }
            startForegroundNotification();
            startCapture(resultCode, resultData);
        }
        return START_NOT_STICKY;
    }

    @Override
    public void onDestroy() {
        stopEverything();
        super.onDestroy();
    }

    private void startForegroundNotification() {
        NotificationManager nm = (NotificationManager) getSystemService(NOTIFICATION_SERVICE);
        if (Build.VERSION.SDK_INT >= 26 && nm != null) {
            NotificationChannel ch = new NotificationChannel(
                    CHANNEL_ID, "CranDesk Screen Share", NotificationManager.IMPORTANCE_LOW);
            nm.createNotificationChannel(ch);
        }
        Intent stopIntent = new Intent(this, CranDeskCaptureService.class);
        stopIntent.setAction(ACTION_STOP);
        int piFlags = Build.VERSION.SDK_INT >= 23
                ? (PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_IMMUTABLE)
                : PendingIntent.FLAG_UPDATE_CURRENT;
        PendingIntent stopPi = PendingIntent.getService(this, 1, stopIntent, piFlags);

        boolean hasControl = CranDeskAccessibilityService.isEnabled(this);
        String subtitle = hasControl
                ? "Sharing screen & remote control on port 9970"
                : "Sharing screen (view-only — enable Accessibility for remote control)";

        Notification.Builder nb = Build.VERSION.SDK_INT >= 26
                ? new Notification.Builder(this, CHANNEL_ID)
                : new Notification.Builder(this);
        Notification notif = nb
                .setContentTitle("CranDesk Screen Sharing")
                .setContentText(subtitle)
                .setSmallIcon(android.R.drawable.presence_video_online)
                .addAction(new Notification.Action.Builder(
                        android.R.drawable.ic_menu_close_clear_cancel, "Stop", stopPi).build())
                .setOngoing(true)
                .build();
        if (Build.VERSION.SDK_INT >= 29) {
            startForeground(NOTIF_ID, notif, ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION);
        } else {
            startForeground(NOTIF_ID, notif);
        }
    }

    private int[] queryDisplayMetrics() {
        WindowManager wm = (WindowManager) getSystemService(Context.WINDOW_SERVICE);
        DisplayMetrics dm = new DisplayMetrics();
        int refreshHz = 60;
        if (wm != null) {
            Display disp = wm.getDefaultDisplay();
            if (disp != null) {
                disp.getRealMetrics(dm);
                refreshHz = Math.max(30, Math.round(disp.getRefreshRate()));
            }
        }
        int dispW = Math.max(160, dm.widthPixels);
        int dispH = Math.max(160, dm.heightPixels);
        int dpi = Math.max(120, dm.densityDpi);
        return new int[] { dispW, dispH, refreshHz, dpi };
    }

    private void warnMissingA11y() {
        long now = System.currentTimeMillis();
        if (now - lastMissingA11yWarnMs > 3000L) {
            lastMissingA11yWarnMs = now;
            Log.w(TAG, "Remote input dropped: CranDeskAccessibilityService is not enabled");
        }
    }

    private void startCapture(int resultCode, Intent resultData) {
        stopEverything();
        if (!CranDeskHostBridge.ensureNativeLoaded(getApplicationInfo().sourceDir)) {
            stopSelf();
            return;
        }
        MediaProjectionManager mgr =
                (MediaProjectionManager) getSystemService(Context.MEDIA_PROJECTION_SERVICE);
        if (mgr == null) {
            stopSelf();
            return;
        }
        projection = mgr.getMediaProjection(resultCode, resultData);
        if (projection == null) {
            Log.e(TAG, "getMediaProjection returned null");
            stopSelf();
            return;
        }

        int[] metrics = queryDisplayMetrics();
        final int dispW = metrics[0];
        final int dispH = metrics[1];
        final int refreshHz = metrics[2];
        final int dpi = metrics[3];
        currentDispW = dispW;
        currentDispH = dispH;

        Handler mainHandler = new Handler(Looper.getMainLooper());
        projection.registerCallback(new MediaProjection.Callback() {
            @Override
            public void onStop() {
                Log.i(TAG, "MediaProjection stopped by system");
                stopEverything();
                stopSelf();
            }
        }, mainHandler);

        displayManager = (DisplayManager) getSystemService(Context.DISPLAY_SERVICE);
        if (displayManager != null) {
            displayListener = new DisplayManager.DisplayListener() {
                @Override
                public void onDisplayAdded(int displayId) {}
                @Override
                public void onDisplayRemoved(int displayId) {}
                @Override
                public void onDisplayChanged(int displayId) {
                    if (displayId != Display.DEFAULT_DISPLAY || !running) {
                        return;
                    }
                    int[] m = queryDisplayMetrics();
                    if (m[0] != currentDispW || m[1] != currentDispH) {
                        currentDispW = m[0];
                        currentDispH = m[1];
                        CranDeskHostBridge.nativeOnDisplayInfo(m[0], m[1], m[2]);
                        Log.i(TAG, "Display rotated -> " + m[0] + "x" + m[1] + "@" + m[2] + "Hz");
                    }
                }
            };
            displayManager.registerDisplayListener(displayListener, mainHandler);
        }

        try {
            encoder = new CranDeskEncoder(dispW, dispH, refreshHz, 16_000_000, (newSurface, w, h) -> {
                VirtualDisplay vd = virtualDisplay;
                if (vd != null && newSurface != null) {
                    vd.setSurface(newSurface);
                }
            });
            Surface surface = encoder.start();
            virtualDisplay = projection.createVirtualDisplay(
                    "CranDesk",
                    encoder.getWidth(),
                    encoder.getHeight(),
                    dpi,
                    DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR,
                    surface,
                    null,
                    null);
        } catch (Exception e) {
            Log.e(TAG, "Failed starting VirtualDisplay/encoder", e);
            stopEverything();
            stopSelf();
            return;
        }

        CranDeskHostBridge.setDelegate(new CranDeskHostBridge.Delegate() {
            @Override
            public void onRequestKeyframe() {
                CranDeskEncoder enc = encoder;
                if (enc != null) {
                    enc.requestKeyframe();
                }
            }

            @Override
            public void onSetVideoMode(boolean wantVideo) {
                CranDeskEncoder enc = encoder;
                if (enc != null) {
                    enc.setVideoMode(wantVideo);
                }
            }

            @Override
            public void onTouchEvent(int action, float x, float y) {
                CranDeskAccessibilityService svc = CranDeskAccessibilityService.getInstance();
                if (svc != null) {
                    svc.handleTouch(action, x, y);
                } else {
                    warnMissingA11y();
                }
            }

            @Override
            public void onScrollEvent(float x, float y, float dx, float dy) {
                CranDeskAccessibilityService svc = CranDeskAccessibilityService.getInstance();
                if (svc != null) {
                    svc.handleScroll(x, y, dx, dy);
                } else {
                    warnMissingA11y();
                }
            }

            @Override
            public void onKeyEvent(int androidKeyCode, boolean down, int metaState) {
                CranDeskAccessibilityService svc = CranDeskAccessibilityService.getInstance();
                if (svc != null) {
                    svc.handleKey(androidKeyCode, down, metaState);
                } else {
                    warnMissingA11y();
                }
            }

            @Override
            public void onTextInput(String text) {
                CranDeskAccessibilityService svc = CranDeskAccessibilityService.getInstance();
                if (svc != null) {
                    svc.handleText(text);
                } else {
                    warnMissingA11y();
                }
            }

            @Override
            public void onGlobalAction(int action) {
                CranDeskAccessibilityService svc = CranDeskAccessibilityService.getInstance();
                if (svc != null) {
                    svc.handleGlobal(action);
                } else {
                    warnMissingA11y();
                }
            }
        });

        File cfgDir = new File(getFilesDir(), "crandesk");
        String model = Build.MODEL != null && !Build.MODEL.isEmpty() ? Build.MODEL : "Android";
        boolean ok = CranDeskHostBridge.nativeStartHost(
                model, 9970, cfgDir.getAbsolutePath(), dispW, dispH, refreshHz, false, "");
        if (!ok) {
            Log.e(TAG, "nativeStartHost failed");
            stopEverything();
            stopSelf();
            return;
        }
        running = true;
        Log.i(TAG, "In-app CranDesk host running (" + dispW + "x" + dispH + " enc="
                + encoder.getWidth() + "x" + encoder.getHeight()
                + " a11y=" + (CranDeskAccessibilityService.getInstance() != null) + ")");
    }

    private void stopEverything() {
        running = false;
        if (displayManager != null && displayListener != null) {
            try {
                displayManager.unregisterDisplayListener(displayListener);
            } catch (Exception ignored) {
            }
            displayListener = null;
        }
        CranDeskHostBridge.setDelegate(null);
        if (CranDeskHostBridge.ensureNativeLoaded(null)) {
            CranDeskHostBridge.nativeStopHost();
        }
        if (virtualDisplay != null) {
            try {
                virtualDisplay.release();
            } catch (Exception ignored) {
            }
            virtualDisplay = null;
        }
        if (encoder != null) {
            encoder.stop();
            encoder = null;
        }
        if (projection != null) {
            try {
                projection.stop();
            } catch (Exception ignored) {
            }
            projection = null;
        }
    }
}
