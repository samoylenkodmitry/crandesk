package dev.crandesk.app;

import android.graphics.Rect;
import android.hardware.display.VirtualDisplay;
import android.os.Build;
import android.os.IBinder;
import android.os.Looper;
import android.os.SystemClock;
import android.view.InputDevice;
import android.view.InputEvent;
import android.view.KeyCharacterMap;
import android.view.KeyEvent;
import android.view.MotionEvent;
import android.view.Surface;

import java.lang.reflect.Field;
import java.lang.reflect.Method;

/**
 * Variant 2 (ADB/shell-privileged {@code scrcpy}-style CranDesk host):
 * Launched via:
 * <pre>
 *   CLASSPATH=$(pm path dev.crandesk.app | cut -d: -f2) \
 *     app_process /system/bin dev.crandesk.app.CranDeskShellMain \
 *     [--port 9970] [--name Pixel] [--auto-trust] [--trust-pubkey &lt;hex&gt;]
 * </pre>
 *
 * Uses Android's shell-privileged display mirroring ({@code DisplayManager.createVirtualDisplay}
 * on Android 14–17+, {@code SurfaceControl.createDisplay} on Android 10–13) into zero-copy
 * {@link CranDeskEncoder} and injects real {@code MotionEvent}/{@code KeyEvent} directly via
 * {@code InputManager.injectInputEvent} with zero consent popups.
 */
public final class CranDeskShellMain {
    private static final int INJECT_INPUT_EVENT_MODE_ASYNC = 0;

    private static VirtualDisplay mirrorVirtualDisplay;
    private static IBinder surfaceControlDisplay;
    private static int dispWidth = 1080;
    private static int dispHeight = 1920;
    private static int dispRefreshHz = 60;
    private static int dispLayerStack = 0;
    private static CranDeskEncoder encoder;

    private static Object inputManagerObj;
    private static Method injectInputMethod;
    private static Method setDisplayIdMethod;
    private static KeyCharacterMap keyCharMap;
    private static long pointerDownTime = 0L;

    public static void main(String[] args) {
        int port = 9970;
        String name = Build.MODEL != null && !Build.MODEL.isEmpty() ? Build.MODEL : "Android";
        String configDir = "/data/local/tmp/crandesk";
        String apkPath = System.getenv("CLASSPATH");
        boolean autoTrust = false;
        String trustPubkey = "";

        for (int i = 0; i < args.length; i++) {
            switch (args[i]) {
                case "--port":
                    if (i + 1 < args.length) port = Integer.parseInt(args[++i]);
                    break;
                case "--name":
                    if (i + 1 < args.length) name = args[++i];
                    break;
                case "--config-dir":
                    if (i + 1 < args.length) configDir = args[++i];
                    break;
                case "--apk":
                    if (i + 1 < args.length) apkPath = args[++i];
                    break;
                case "--auto-trust":
                    autoTrust = true;
                    break;
                case "--trust-pubkey":
                    if (i + 1 < args.length) trustPubkey = args[++i];
                    break;
                default:
                    break;
            }
        }

        try {
            Looper.prepareMainLooper();
        } catch (Throwable ignored) {
        }

        System.out.println("[CranDeskShell] loading native library from apk=" + apkPath);
        if (!CranDeskHostBridge.ensureNativeLoaded(apkPath)) {
            System.err.println("[CranDeskShell] FATAL: failed to load libcrandesk_app.so");
            System.exit(1);
        }

        initDisplayInfo();
        initInputManager();
        keyCharMap = KeyCharacterMap.load(KeyCharacterMap.VIRTUAL_KEYBOARD);

        System.out.println("[CranDeskShell] display=" + dispWidth + "x" + dispHeight
                + "@" + dispRefreshHz + "Hz sdk=" + Build.VERSION.SDK_INT);

        try {
            encoder = new CranDeskEncoder(dispWidth, dispHeight, dispRefreshHz, 20_000_000,
                    (newSurface, w, h) -> {
                        try {
                            updateMirrorSurface(newSurface, w, h);
                        } catch (Throwable t) {
                            System.err.println("[CranDeskShell] updateMirrorSurface failed: " + t);
                        }
                    });
            Surface initialSurface = encoder.start();
            startMirrorDisplay(initialSurface, encoder.getWidth(), encoder.getHeight());
        } catch (Throwable t) {
            System.err.println("[CranDeskShell] FATAL: display capture init failed: " + t);
            t.printStackTrace(System.err);
            System.exit(2);
        }

        CranDeskHostBridge.setDelegate(new CranDeskHostBridge.Delegate() {
            @Override
            public void onRequestKeyframe() {
                if (encoder != null) {
                    encoder.requestKeyframe();
                }
            }

            @Override
            public void onSetVideoMode(boolean wantVideo) {
                if (encoder != null) {
                    encoder.setVideoMode(wantVideo);
                }
            }

            @Override
            public void onTouchEvent(int action, float x, float y) {
                injectTouch(action, x, y);
            }

            @Override
            public void onScrollEvent(float x, float y, float dx, float dy) {
                injectScroll(x, y, dx, dy);
            }

            @Override
            public void onKeyEvent(int androidKeyCode, boolean down, int metaState) {
                injectKey(androidKeyCode, down, metaState);
            }

            @Override
            public void onTextInput(String text) {
                injectText(text);
            }

            @Override
            public void onGlobalAction(int action) {
                if (action == CranDeskHostBridge.GLOBAL_BACK) {
                    injectKeyClick(KeyEvent.KEYCODE_BACK);
                } else if (action == CranDeskHostBridge.GLOBAL_HOME) {
                    injectKeyClick(KeyEvent.KEYCODE_HOME);
                } else if (action == CranDeskHostBridge.GLOBAL_RECENTS) {
                    injectKeyClick(KeyEvent.KEYCODE_APP_SWITCH);
                }
            }
        });

        // Wake the device screen cleanly so the first frame is immediately live.
        injectKeyClick(KeyEvent.KEYCODE_WAKEUP);

        boolean ok = CranDeskHostBridge.nativeStartHost(
                name, port, configDir, dispWidth, dispHeight, dispRefreshHz, autoTrust, trustPubkey);
        if (!ok) {
            System.err.println("[CranDeskShell] FATAL: nativeStartHost failed on port " + port);
            System.exit(3);
        }
        System.out.println("[CranDeskShell] READY name='" + name + "' port=" + port
                + " enc=" + encoder.getWidth() + "x" + encoder.getHeight());
        System.out.flush();

        startRotationWatcher();

        Runtime.getRuntime().addShutdownHook(new Thread(() -> {
            CranDeskHostBridge.nativeStopHost();
            stopMirrorDisplay();
            if (encoder != null) {
                encoder.stop();
            }
        }));

        Looper.loop();
    }

    private static void initDisplayInfo() {
        try {
            Class<?> dmgCls = Class.forName("android.hardware.display.DisplayManagerGlobal");
            Object dmg = dmgCls.getMethod("getInstance").invoke(null);
            Object info = dmgCls.getMethod("getDisplayInfo", int.class).invoke(dmg, 0);
            if (info != null) {
                Class<?> infoCls = info.getClass();
                dispWidth = infoCls.getField("logicalWidth").getInt(info);
                dispHeight = infoCls.getField("logicalHeight").getInt(info);
                try {
                    dispLayerStack = infoCls.getField("layerStack").getInt(info);
                } catch (Throwable ignored) {
                }
                try {
                    Method getRefresh = infoCls.getMethod("getRefreshRate");
                    float rr = (Float) getRefresh.invoke(info);
                    if (rr >= 24f && rr <= 240f) {
                        dispRefreshHz = Math.round(rr);
                    }
                } catch (Throwable ignored) {
                }
            }
        } catch (Throwable t) {
            System.err.println("[CranDeskShell] DisplayManagerGlobal query fallback: " + t);
        }
    }

    private static void startMirrorDisplay(Surface surface, int w, int h) throws Exception {
        // Android 14–17 (SDK 34+): use DisplayManager.createVirtualDisplay(name, w, h, displayId, surface)
        try {
            Class<?> dmCls = Class.forName("android.hardware.display.DisplayManager");
            Method m = dmCls.getMethod(
                    "createVirtualDisplay",
                    String.class, int.class, int.class, int.class, Surface.class);
            Object vd = m.invoke(null, "crandesk", w, h, 0, surface);
            if (vd instanceof VirtualDisplay) {
                mirrorVirtualDisplay = (VirtualDisplay) vd;
                System.out.println("[CranDeskShell] capture backend: DisplayManager.createVirtualDisplay");
                return;
            }
        } catch (Throwable t) {
            System.out.println("[CranDeskShell] DisplayManager.createVirtualDisplay unavailable ("
                    + t.getClass().getSimpleName() + "), trying SurfaceControl...");
        }

        // Android 10–13 (SDK 29–33): classic SurfaceControl.createDisplay mirror
        Class<?> scCls = Class.forName("android.view.SurfaceControl");
        Method createDisp = scCls.getMethod("createDisplay", String.class, boolean.class);
        surfaceControlDisplay = (IBinder) createDisp.invoke(null, "crandesk", false);
        applySurfaceControlSurface(scCls, surfaceControlDisplay, surface, w, h);
        System.out.println("[CranDeskShell] capture backend: SurfaceControl.createDisplay");
    }

    private static void updateMirrorSurface(Surface newSurface, int w, int h) throws Exception {
        if (mirrorVirtualDisplay != null) {
            mirrorVirtualDisplay.setSurface(newSurface);
            return;
        }
        if (surfaceControlDisplay != null) {
            Class<?> scCls = Class.forName("android.view.SurfaceControl");
            applySurfaceControlSurface(scCls, surfaceControlDisplay, newSurface, w, h);
        }
    }

    private static void applySurfaceControlSurface(
            Class<?> scCls, IBinder display, Surface surface, int w, int h) throws Exception {
        Method openTx = scCls.getMethod("openTransaction");
        Method closeTx = scCls.getMethod("closeTransaction");
        Method setSurf = scCls.getMethod("setDisplaySurface", IBinder.class, Surface.class);
        Method setProj = scCls.getMethod(
                "setDisplayProjection", IBinder.class, int.class, Rect.class, Rect.class);
        Method setStack = scCls.getMethod("setDisplayLayerStack", IBinder.class, int.class);
        openTx.invoke(null);
        try {
            setSurf.invoke(null, display, surface);
            setProj.invoke(null, display, 0,
                    new Rect(0, 0, dispWidth, dispHeight),
                    new Rect(0, 0, w, h));
            setStack.invoke(null, display, dispLayerStack);
        } finally {
            closeTx.invoke(null);
        }
    }

    private static void stopMirrorDisplay() {
        if (mirrorVirtualDisplay != null) {
            try {
                mirrorVirtualDisplay.release();
            } catch (Throwable ignored) {
            }
            mirrorVirtualDisplay = null;
        }
        if (surfaceControlDisplay != null) {
            try {
                Class<?> scCls = Class.forName("android.view.SurfaceControl");
                scCls.getMethod("destroyDisplay", IBinder.class).invoke(null, surfaceControlDisplay);
            } catch (Throwable ignored) {
            }
            surfaceControlDisplay = null;
        }
    }

    private static void startRotationWatcher() {
        Thread t = new Thread(() -> {
            while (CranDeskHostBridge.nativeIsHostRunning()) {
                try {
                    Thread.sleep(750);
                } catch (InterruptedException ignored) {
                    return;
                }
                int prevW = dispWidth;
                int prevH = dispHeight;
                initDisplayInfo();
                if (dispWidth != prevW || dispHeight != prevH) {
                    System.out.println("[CranDeskShell] display rotated -> "
                            + dispWidth + "x" + dispHeight + "@" + dispRefreshHz + "Hz");
                    CranDeskHostBridge.nativeOnDisplayInfo(dispWidth, dispHeight, dispRefreshHz);
                }
            }
        }, "crandesk-shell-rot");
        t.setDaemon(true);
        t.start();
    }

    private static void initInputManager() {
        try {
            setDisplayIdMethod = InputEvent.class.getMethod("setDisplayId", int.class);
        } catch (Throwable ignored) {
            setDisplayIdMethod = null;
        }
        String[] candidates = new String[] {
                "android.hardware.input.InputManagerGlobal",
                "android.hardware.input.InputManager",
        };
        for (String clsName : candidates) {
            try {
                Class<?> cls = Class.forName(clsName);
                Object inst = cls.getMethod("getInstance").invoke(null);
                Method m = cls.getMethod("injectInputEvent", InputEvent.class, int.class);
                inputManagerObj = inst;
                injectInputMethod = m;
                System.out.println("[CranDeskShell] input backend: " + clsName
                        + (setDisplayIdMethod != null ? " (displayId=0)" : ""));
                return;
            } catch (Throwable ignored) {
            }
        }
        System.err.println("[CranDeskShell] WARN: InputManager unavailable");
    }

    private static void injectEvent(InputEvent ev) {
        if (inputManagerObj == null || injectInputMethod == null) {
            return;
        }
        try {
            if (setDisplayIdMethod != null) {
                setDisplayIdMethod.invoke(ev, 0);
            }
            injectInputMethod.invoke(inputManagerObj, ev, INJECT_INPUT_EVENT_MODE_ASYNC);
        } catch (Throwable t) {
            System.err.println("[CranDeskShell] injectInputEvent error: " + t);
        }
    }

    private static void injectTouch(int action, float x, float y) {
        if (action == CranDeskHostBridge.TOUCH_HOVER) {
            return;
        }
        long now = SystemClock.uptimeMillis();
        int motionAction;
        if (action == CranDeskHostBridge.TOUCH_DOWN) {
            pointerDownTime = now;
            motionAction = MotionEvent.ACTION_DOWN;
        } else if (action == CranDeskHostBridge.TOUCH_UP) {
            motionAction = MotionEvent.ACTION_UP;
        } else {
            motionAction = MotionEvent.ACTION_MOVE;
        }
        if (pointerDownTime == 0L) {
            pointerDownTime = now;
        }
        MotionEvent.PointerProperties[] props = new MotionEvent.PointerProperties[1];
        props[0] = new MotionEvent.PointerProperties();
        props[0].id = 0;
        props[0].toolType = MotionEvent.TOOL_TYPE_FINGER;

        MotionEvent.PointerCoords[] coords = new MotionEvent.PointerCoords[1];
        coords[0] = new MotionEvent.PointerCoords();
        coords[0].x = x;
        coords[0].y = y;
        coords[0].pressure = (motionAction == MotionEvent.ACTION_UP) ? 0.0f : 1.0f;
        coords[0].size = 1.0f;

        MotionEvent ev = MotionEvent.obtain(
                pointerDownTime,
                now,
                motionAction,
                1,
                props,
                coords,
                0,
                0,
                1.0f,
                1.0f,
                0,
                0,
                InputDevice.SOURCE_TOUCHSCREEN,
                0);
        injectEvent(ev);
        ev.recycle();
    }

    private static void injectScroll(float x, float y, float dx, float dy) {
        long now = SystemClock.uptimeMillis();
        MotionEvent.PointerProperties[] props = new MotionEvent.PointerProperties[1];
        props[0] = new MotionEvent.PointerProperties();
        props[0].id = 0;
        props[0].toolType = MotionEvent.TOOL_TYPE_MOUSE;

        MotionEvent.PointerCoords[] coords = new MotionEvent.PointerCoords[1];
        coords[0] = new MotionEvent.PointerCoords();
        coords[0].x = x;
        coords[0].y = y;
        coords[0].setAxisValue(MotionEvent.AXIS_HSCROLL, dx / 40.0f);
        coords[0].setAxisValue(MotionEvent.AXIS_VSCROLL, dy / 40.0f);

        MotionEvent ev = MotionEvent.obtain(
                now,
                now,
                MotionEvent.ACTION_SCROLL,
                1,
                props,
                coords,
                0,
                0,
                1.0f,
                1.0f,
                0,
                0,
                InputDevice.SOURCE_MOUSE,
                0);
        injectEvent(ev);
        ev.recycle();
    }

    private static void injectKey(int keyCode, boolean down, int metaState) {
        long now = SystemClock.uptimeMillis();
        KeyEvent ev = new KeyEvent(
                now,
                now,
                down ? KeyEvent.ACTION_DOWN : KeyEvent.ACTION_UP,
                keyCode,
                0,
                metaState,
                KeyCharacterMap.VIRTUAL_KEYBOARD,
                0,
                0,
                InputDevice.SOURCE_KEYBOARD);
        injectEvent(ev);
    }

    private static void injectKeyClick(int keyCode) {
        injectKey(keyCode, true, 0);
        injectKey(keyCode, false, 0);
    }

    private static void injectText(String text) {
        if (text == null || text.isEmpty() || keyCharMap == null) {
            return;
        }
        KeyEvent[] events = keyCharMap.getEvents(text.toCharArray());
        if (events != null) {
            for (KeyEvent ev : events) {
                injectEvent(ev);
            }
        }
    }
}
