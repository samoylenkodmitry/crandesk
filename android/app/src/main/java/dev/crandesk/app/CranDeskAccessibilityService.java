package dev.crandesk.app;

import android.accessibilityservice.AccessibilityService;
import android.accessibilityservice.GestureDescription;
import android.content.ClipData;
import android.content.ClipboardManager;
import android.content.ComponentName;
import android.content.Context;
import android.content.Intent;
import android.graphics.Path;
import android.os.Build;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.provider.Settings;
import android.text.TextUtils;
import android.util.Log;
import android.view.KeyCharacterMap;
import android.view.KeyEvent;
import android.view.accessibility.AccessibilityEvent;
import android.view.accessibility.AccessibilityNodeInfo;

import java.util.ArrayList;
import java.util.List;

/**
 * AccessibilityService providing touch, drag, scroll, Back/Home/Recents, and keyboard/text
 * injection for Variant 1 (standalone in-app Android host without USB/ADB).
 */
public final class CranDeskAccessibilityService extends AccessibilityService {
    private static final String TAG = "CranDeskA11y";
    private static volatile CranDeskAccessibilityService instance;

    private final Handler mainHandler = new Handler(Looper.getMainLooper());
    private final List<float[]> dragPoints = new ArrayList<>();
    private long dragDownMs = 0L;
    private KeyCharacterMap keyCharMap;

    public static CranDeskAccessibilityService getInstance() {
        return instance;
    }

    public static boolean isEnabled(Context context) {
        if (instance != null) {
            return true;
        }
        if (context == null) {
            return false;
        }
        try {
            String enabled = Settings.Secure.getString(
                    context.getContentResolver(),
                    Settings.Secure.ENABLED_ACCESSIBILITY_SERVICES);
            if (TextUtils.isEmpty(enabled)) {
                return false;
            }
            String expectedFlat = new ComponentName(context, CranDeskAccessibilityService.class)
                    .flattenToString();
            String expectedShort = new ComponentName(context, CranDeskAccessibilityService.class)
                    .flattenToShortString();
            for (String item : enabled.split(":")) {
                if (expectedFlat.equalsIgnoreCase(item) || expectedShort.equalsIgnoreCase(item)
                        || item.endsWith("/.CranDeskAccessibilityService")
                        || item.endsWith("/dev.crandesk.app.CranDeskAccessibilityService")) {
                    return true;
                }
            }
        } catch (Throwable ignored) {
        }
        return false;
    }

    public static void openSettings(Context context) {
        if (context == null) {
            return;
        }
        Intent intent = new Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS);
        intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
        context.startActivity(intent);
    }

    @Override
    protected void onServiceConnected() {
        super.onServiceConnected();
        instance = this;
        try {
            keyCharMap = KeyCharacterMap.load(KeyCharacterMap.VIRTUAL_KEYBOARD);
        } catch (Throwable ignored) {
        }
        if (CranDeskHostBridge.ensureNativeLoaded(null)) {
            CranDeskHostBridge.nativeNotifyStateChanged();
        }
        Log.i(TAG, "CranDeskAccessibilityService connected");
    }

    @Override
    public void onAccessibilityEvent(AccessibilityEvent event) {
    }

    @Override
    public void onInterrupt() {
    }

    @Override
    public void onDestroy() {
        if (instance == this) {
            instance = null;
        }
        if (CranDeskHostBridge.ensureNativeLoaded(null)) {
            CranDeskHostBridge.nativeNotifyStateChanged();
        }
        super.onDestroy();
    }

    public void handleTouch(int action, float x, float y) {
        if (Build.VERSION.SDK_INT < 24) {
            return;
        }
        final float cx = Math.max(1f, x);
        final float cy = Math.max(1f, y);
        mainHandler.post(() -> {
            if (action == CranDeskHostBridge.TOUCH_DOWN) {
                dragPoints.clear();
                dragPoints.add(new float[] { cx, cy });
                dragDownMs = System.currentTimeMillis();
            } else if (action == CranDeskHostBridge.TOUCH_MOVE) {
                if (dragPoints.isEmpty()) {
                    dragPoints.add(new float[] { cx, cy });
                    dragDownMs = System.currentTimeMillis();
                } else {
                    float[] last = dragPoints.get(dragPoints.size() - 1);
                    float dx = cx - last[0];
                    float dy = cy - last[1];
                    if (dx * dx + dy * dy >= 36f && dragPoints.size() < 64) {
                        dragPoints.add(new float[] { cx, cy });
                    }
                }
            } else if (action == CranDeskHostBridge.TOUCH_UP) {
                if (dragPoints.isEmpty()) {
                    dragPoints.add(new float[] { cx, cy });
                } else {
                    float[] last = dragPoints.get(dragPoints.size() - 1);
                    if (Math.hypot(cx - last[0], cy - last[1]) >= 2.0) {
                        dragPoints.add(new float[] { cx, cy });
                    }
                }
                Path path = new Path();
                float[] first = dragPoints.get(0);
                path.moveTo(first[0], first[1]);
                double totalDist = 0.0;
                if (dragPoints.size() == 1) {
                    // Non-zero subpixel line guarantees tap delivery across all Android OEMs.
                    path.lineTo(first[0] + 0.1f, first[1]);
                } else {
                    for (int i = 1; i < dragPoints.size(); i++) {
                        float[] prev = dragPoints.get(i - 1);
                        float[] pt = dragPoints.get(i);
                        totalDist += Math.hypot(pt[0] - prev[0], pt[1] - prev[1]);
                        path.lineTo(pt[0], pt[1]);
                    }
                }
                long held = Math.max(0L, System.currentTimeMillis() - dragDownMs);
                long durationMs = totalDist < 12.0
                        ? Math.max(40L, Math.min(held > 0 ? held : 50L, 800L))
                        : Math.max(90L, Math.min(held > 0 ? held : 180L, 480L));
                dragPoints.clear();
                GestureDescription.StrokeDescription stroke =
                        new GestureDescription.StrokeDescription(path, 0L, durationMs);
                boolean ok = dispatchGesture(
                        new GestureDescription.Builder().addStroke(stroke).build(),
                        new GestureResultCallback() {
                            @Override
                            public void onCancelled(GestureDescription gestureDescription) {
                                Log.w(TAG, "Touch gesture cancelled");
                            }
                        },
                        null);
                if (!ok) {
                    Log.w(TAG, "dispatchGesture returned false at (" + cx + "," + cy + ")");
                }
            }
        });
    }

    public void handleScroll(float x, float y, float dx, float dy) {
        if (Build.VERSION.SDK_INT < 24) {
            return;
        }
        mainHandler.post(() -> {
            float sx = Math.max(20f, x);
            float sy = Math.max(20f, y);
            float ex = Math.max(10f, sx + clamp(dx * 3.2f, -520f, 520f));
            float ey = Math.max(10f, sy + clamp(dy * 3.2f, -520f, 520f));
            if (Math.hypot(ex - sx, ey - sy) < 4.0) {
                return;
            }
            Path path = new Path();
            path.moveTo(sx, sy);
            path.lineTo(ex, ey);
            GestureDescription.StrokeDescription stroke =
                    new GestureDescription.StrokeDescription(path, 0L, 140L);
            dispatchGesture(new GestureDescription.Builder().addStroke(stroke).build(), null, null);
        });
    }

    public void handleGlobal(int action) {
        mainHandler.post(() -> {
            if (action == CranDeskHostBridge.GLOBAL_BACK) {
                performGlobalAction(GLOBAL_ACTION_BACK);
            } else if (action == CranDeskHostBridge.GLOBAL_HOME) {
                performGlobalAction(GLOBAL_ACTION_HOME);
            } else if (action == CranDeskHostBridge.GLOBAL_RECENTS) {
                performGlobalAction(GLOBAL_ACTION_RECENTS);
            }
        });
    }

    public void handleKey(int androidKeyCode, boolean down, int metaState) {
        if (!down) {
            return;
        }
        if (androidKeyCode == KeyEvent.KEYCODE_ESCAPE || androidKeyCode == KeyEvent.KEYCODE_BACK) {
            handleGlobal(CranDeskHostBridge.GLOBAL_BACK);
            return;
        }
        if (androidKeyCode == KeyEvent.KEYCODE_HOME) {
            handleGlobal(CranDeskHostBridge.GLOBAL_HOME);
            return;
        }
        if (androidKeyCode == KeyEvent.KEYCODE_APP_SWITCH) {
            handleGlobal(CranDeskHostBridge.GLOBAL_RECENTS);
            return;
        }
        if (androidKeyCode == KeyEvent.KEYCODE_DEL) {
            mainHandler.post(() -> {
                AccessibilityNodeInfo node = findFocus(AccessibilityNodeInfo.FOCUS_INPUT);
                if (node == null) {
                    return;
                }
                try {
                    CharSequence cur = node.getText();
                    if (cur != null && cur.length() > 0) {
                        Bundle args = new Bundle();
                        args.putCharSequence(
                                AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE,
                                cur.subSequence(0, cur.length() - 1));
                        node.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, args);
                    }
                } finally {
                    node.recycle();
                }
            });
            return;
        }
        if (androidKeyCode == KeyEvent.KEYCODE_ENTER) {
            if (Build.VERSION.SDK_INT >= 30) {
                mainHandler.post(() -> {
                    AccessibilityNodeInfo node = findFocus(AccessibilityNodeInfo.FOCUS_INPUT);
                    if (node == null) {
                        return;
                    }
                    try {
                        if (!node.performAction(
                                AccessibilityNodeInfo.AccessibilityAction.ACTION_IME_ENTER.getId())) {
                            appendTextToNode(node, "\n");
                        }
                    } finally {
                        node.recycle();
                    }
                });
            } else {
                handleText("\n");
            }
            return;
        }
        if (androidKeyCode == KeyEvent.KEYCODE_SPACE) {
            handleText(" ");
            return;
        }
        if (androidKeyCode == KeyEvent.KEYCODE_TAB) {
            handleText("\t");
            return;
        }
        // Translate printable desktop keyboard keys (letters, digits, punctuation) into text!
        KeyCharacterMap map = keyCharMap;
        if (map == null) {
            try {
                map = KeyCharacterMap.load(KeyCharacterMap.VIRTUAL_KEYBOARD);
                keyCharMap = map;
            } catch (Throwable ignored) {
            }
        }
        if (map != null) {
            int ch = map.get(androidKeyCode, metaState);
            if (ch > 0 && !Character.isISOControl(ch)) {
                handleText(new String(Character.toChars(ch)));
            }
        }
    }

    public void handleText(String text) {
        if (text == null || text.isEmpty()) {
            return;
        }
        mainHandler.post(() -> {
            AccessibilityNodeInfo node = findFocus(AccessibilityNodeInfo.FOCUS_INPUT);
            if (node == null) {
                return;
            }
            try {
                appendTextToNode(node, text);
            } finally {
                node.recycle();
            }
        });
    }

    private void appendTextToNode(AccessibilityNodeInfo node, String text) {
        ClipboardManager cm = (ClipboardManager) getSystemService(CLIPBOARD_SERVICE);
        if (cm != null) {
            cm.setPrimaryClip(ClipData.newPlainText("crandesk", text));
            if (node.performAction(AccessibilityNodeInfo.ACTION_PASTE)) {
                return;
            }
        }
        CharSequence cur = node.getText();
        String next = (cur != null ? cur.toString() : "") + text;
        Bundle args = new Bundle();
        args.putCharSequence(
                AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE, next);
        node.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, args);
    }

    private static float clamp(float v, float lo, float hi) {
        return Math.max(lo, Math.min(hi, v));
    }
}
