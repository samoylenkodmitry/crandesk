package dev.crandesk.app;

import android.content.Context;
import android.content.Intent;
import android.util.Log;

/**
 * Shared JNI bridge between Rust {@code crandesk-host} and either:
 * <ul>
 *   <li>Variant 1: In-app {@link CranDeskCaptureService} + {@link CranDeskAccessibilityService}</li>
 *   <li>Variant 2: ADB/shell-privileged {@link CranDeskShellMain}</li>
 * </ul>
 */
public final class CranDeskHostBridge {
    private static final String TAG = "CranDeskHostBridge";

    public static final int TOUCH_DOWN = 0;
    public static final int TOUCH_UP = 1;
    public static final int TOUCH_MOVE = 2;
    public static final int TOUCH_HOVER = 3;

    public static final int GLOBAL_BACK = 1;
    public static final int GLOBAL_HOME = 2;
    public static final int GLOBAL_RECENTS = 3;

    public static final int CODEC_H264 = 1;
    public static final int CODEC_HEVC = 2;

    public interface Delegate {
        void onRequestKeyframe();
        void onSetVideoMode(boolean wantVideo);
        void onTouchEvent(int action, float x, float y);
        void onScrollEvent(float x, float y, float dx, float dy);
        void onKeyEvent(int androidKeyCode, boolean down, int metaState);
        void onTextInput(String text);
        void onGlobalAction(int action);
    }

    private static volatile Delegate activeDelegate;
    private static volatile boolean nativeLoaded;

    private CranDeskHostBridge() {}

    public static synchronized boolean ensureNativeLoaded(String optionalApkPath) {
        if (nativeLoaded) {
            return true;
        }
        try {
            System.loadLibrary("crandesk_app");
            nativeLoaded = true;
            nativeRegisterBridge();
            return true;
        } catch (UnsatisfiedLinkError firstErr) {
            if (optionalApkPath != null && !optionalApkPath.isEmpty()) {
                String[] abis = new String[] { "arm64-v8a", "armeabi-v7a", "x86_64" };
                for (String abi : abis) {
                    try {
                        System.load(optionalApkPath + "!/lib/" + abi + "/libcrandesk_app.so");
                        nativeLoaded = true;
                        nativeRegisterBridge();
                        return true;
                    } catch (UnsatisfiedLinkError ignored) {
                    }
                }
            }
            Log.e(TAG, "Failed to load libcrandesk_app.so", firstErr);
            return false;
        }
    }

    public static void setDelegate(Delegate delegate) {
        activeDelegate = delegate;
    }

    public static Delegate getDelegate() {
        return activeDelegate;
    }

    // --- Called from Rust AppController on Android ---
    @SuppressWarnings("unused")
    public static void toggleInAppShare(Context context) {
        if (context == null) {
            return;
        }
        if (CranDeskCaptureService.isRunning()) {
            CranDeskCaptureService.stop(context);
        } else {
            Intent intent = new Intent(context, CranDeskShareActivity.class);
            intent.setAction(CranDeskShareActivity.ACTION_START_CAPTURE);
            intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
            context.startActivity(intent);
        }
    }

    @SuppressWarnings("unused")
    public static boolean isAccessibilityEnabled(Context context) {
        return CranDeskAccessibilityService.isEnabled(context);
    }

    @SuppressWarnings("unused")
    public static void openAccessibilitySettings(Context context) {
        CranDeskAccessibilityService.openSettings(context);
    }

    @SuppressWarnings("unused")
    public static boolean isBtHidRunning() {
        return CranDeskBtHidService.isRunning();
    }

    @SuppressWarnings("unused")
    public static void toggleBtHid(Context context) {
        if (context == null) {
            return;
        }
        if (CranDeskBtHidService.isRunning()) {
            CranDeskBtHidService.stop(context);
        } else if (CranDeskBtHidService.hasBluetoothPermission(context)) {
            CranDeskBtHidService.start(context);
        } else {
            Intent intent = new Intent(context, CranDeskShareActivity.class);
            intent.setAction(CranDeskShareActivity.ACTION_REQUEST_BT_HID);
            intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
            context.startActivity(intent);
        }
    }

    // --- Callbacks invoked from Rust crandesk-host::android ---
    @SuppressWarnings("unused")
    public static void onRequestKeyframe() {
        Delegate d = activeDelegate;
        if (d != null) {
            d.onRequestKeyframe();
        }
    }

    @SuppressWarnings("unused")
    public static void onSetVideoMode(boolean wantVideo) {
        Delegate d = activeDelegate;
        if (d != null) {
            d.onSetVideoMode(wantVideo);
        }
    }

    @SuppressWarnings("unused")
    public static void onTouchEvent(int action, float x, float y) {
        Delegate d = activeDelegate;
        if (d != null) {
            d.onTouchEvent(action, x, y);
        }
    }

    @SuppressWarnings("unused")
    public static void onScrollEvent(float x, float y, float dx, float dy) {
        Delegate d = activeDelegate;
        if (d != null) {
            d.onScrollEvent(x, y, dx, dy);
        }
    }

    @SuppressWarnings("unused")
    public static void onKeyEvent(int androidKeyCode, boolean down, int metaState) {
        Delegate d = activeDelegate;
        if (d != null) {
            d.onKeyEvent(androidKeyCode, down, metaState);
        }
    }

    @SuppressWarnings("unused")
    public static void onTextInput(String text) {
        Delegate d = activeDelegate;
        if (d != null) {
            d.onTextInput(text);
        }
    }

    @SuppressWarnings("unused")
    public static void onGlobalAction(int action) {
        Delegate d = activeDelegate;
        if (d != null) {
            d.onGlobalAction(action);
        }
    }

    // --- Native methods implemented in crates/crandesk-app/src/android_host_jni.rs ---
    public static native void nativeRegisterBridge();

    public static native boolean nativeStartHost(
            String name,
            int port,
            String configDir,
            int width,
            int height,
            int refreshHz,
            boolean autoTrust,
            String trustPubkeyHex);

    public static native void nativeStopHost();

    public static native boolean nativeIsHostRunning();

    public static native void nativeOnDisplayInfo(int width, int height, int refreshHz);

    public static native void nativeOnVideoFrame(
            int codecId,
            boolean isKey,
            int width,
            int height,
            byte[] annexB,
            long tCaptureNs);

    public static native void nativeOnRgbaFrame(
            int width,
            int height,
            int stride,
            byte[] rgba,
            long tCaptureNs);

    public static native void nativeNotifyStateChanged();

    public static native byte[] nativeTranslateHidPacket(byte[] crhdPacket);
}
