package dev.crandesk.app;

import android.graphics.PixelFormat;
import android.media.Image;
import android.media.ImageReader;
import android.media.MediaCodec;
import android.media.MediaCodecInfo;
import android.media.MediaFormat;
import android.os.Build;
import android.os.Bundle;
import android.os.Handler;
import android.os.HandlerThread;
import android.util.Log;
import android.view.Surface;

import java.nio.ByteBuffer;

/**
 * Shared low-latency Android screen encoder used by both Variant 1 (MediaProjection) and
 * Variant 2 (ADB shell VirtualDisplay/SurfaceControl).
 *
 * <ul>
 *   <li>Video mode (default): zero-copy {@code VirtualDisplay -> Surface -> MediaCodec} HEVC/H.264</li>
 *   <li>Tiles mode (for CranOS bare-metal native viewer): {@code ImageReader(RGBA_8888)} frames</li>
 * </ul>
 */
public final class CranDeskEncoder {
    private static final String TAG = "CranDeskEncoder";
    private static final int MAX_ENCODE_EDGE = 1920;

    public interface SurfaceListener {
        void onSurfaceChanged(Surface surface, int width, int height);
    }

    private final int encWidth;
    private final int encHeight;
    private final int fps;
    private final int bitrateBps;
    private final SurfaceListener surfaceListener;

    private volatile boolean stopped;
    private volatile boolean videoMode = true;
    private volatile MediaCodec codec;
    private volatile Surface codecSurface;
    private volatile int activeCodecId = CranDeskHostBridge.CODEC_HEVC;
    private volatile byte[] cachedCsd;
    private Thread drainThread;

    private volatile ImageReader imageReader;
    private HandlerThread imageThread;
    private volatile byte[] lastRgbaBytes;
    private volatile int lastRgbaW;
    private volatile int lastRgbaH;
    private volatile int lastRgbaStride;

    public CranDeskEncoder(
            int displayWidth,
            int displayHeight,
            int fps,
            int bitrateBps,
            SurfaceListener surfaceListener) {
        int[] dims = computeEncodeSize(displayWidth, displayHeight, MAX_ENCODE_EDGE);
        this.encWidth = dims[0];
        this.encHeight = dims[1];
        this.fps = Math.max(30, Math.min(fps, 120));
        this.bitrateBps = Math.max(2_000_000, Math.min(bitrateBps, 35_000_000));
        this.surfaceListener = surfaceListener;
    }

    public static int[] computeEncodeSize(int w, int h, int maxEdge) {
        int sw = Math.max(160, w);
        int sh = Math.max(160, h);
        int longest = Math.max(sw, sh);
        double scale = longest > maxEdge ? ((double) maxEdge / (double) longest) : 1.0;
        int ew = (((int) Math.round(sw * scale)) + 8) & ~15;
        int eh = (((int) Math.round(sh * scale)) + 8) & ~15;
        ew = Math.max(160, ew);
        eh = Math.max(160, eh);
        return new int[] { ew, eh };
    }

    public int getWidth() {
        return encWidth;
    }

    public int getHeight() {
        return encHeight;
    }

    public synchronized Surface start() throws Exception {
        stopped = false;
        videoMode = true;
        return startVideoCodec();
    }

    public synchronized void setVideoMode(boolean wantVideo) {
        if (stopped || this.videoMode == wantVideo) {
            return;
        }
        this.videoMode = wantVideo;
        try {
            if (wantVideo) {
                stopImageReader();
                Surface s = startVideoCodec();
                if (surfaceListener != null) {
                    surfaceListener.onSurfaceChanged(s, encWidth, encHeight);
                }
            } else {
                stopVideoCodec();
                Surface s = startImageReader();
                if (surfaceListener != null) {
                    surfaceListener.onSurfaceChanged(s, encWidth, encHeight);
                }
            }
        } catch (Exception e) {
            Log.e(TAG, "Failed switching videoMode=" + wantVideo, e);
        }
    }

    public void requestKeyframe() {
        MediaCodec mc = codec;
        if (mc != null && videoMode && !stopped) {
            try {
                Bundle params = new Bundle();
                params.putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0);
                mc.setParameters(params);
            } catch (Exception e) {
                Log.w(TAG, "requestKeyframe failed", e);
            }
        } else if (!videoMode && !stopped) {
            byte[] rgba = lastRgbaBytes;
            if (rgba != null) {
                CranDeskHostBridge.nativeOnRgbaFrame(
                        lastRgbaW, lastRgbaH, lastRgbaStride, rgba, System.nanoTime());
            }
        }
    }

    public synchronized void stop() {
        stopped = true;
        stopVideoCodec();
        stopImageReader();
    }

    private Surface startVideoCodec() throws Exception {
        stopVideoCodec();
        Exception lastErr = null;
        String[] mimes = new String[] { MediaFormat.MIMETYPE_VIDEO_HEVC, MediaFormat.MIMETYPE_VIDEO_AVC };
        boolean[] lowLatencyModes = Build.VERSION.SDK_INT >= 30
                ? new boolean[] { true, false }
                : new boolean[] { false };
        for (String mime : mimes) {
            for (boolean lowLatency : lowLatencyModes) {
                MediaCodec mc = null;
                try {
                    mc = MediaCodec.createEncoderByType(mime);
                    MediaFormat fmt = MediaFormat.createVideoFormat(mime, encWidth, encHeight);
                    fmt.setInteger(MediaFormat.KEY_COLOR_FORMAT,
                            MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface);
                    fmt.setInteger(MediaFormat.KEY_BIT_RATE, bitrateBps);
                    fmt.setInteger(MediaFormat.KEY_FRAME_RATE, fps);
                    fmt.setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 10);
                    fmt.setLong(MediaFormat.KEY_REPEAT_PREVIOUS_FRAME_AFTER, 100_000L);
                    if (Build.VERSION.SDK_INT >= 29) {
                        fmt.setInteger(MediaFormat.KEY_MAX_B_FRAMES, 0);
                    }
                    if (lowLatency && Build.VERSION.SDK_INT >= 30) {
                        fmt.setInteger(MediaFormat.KEY_LOW_LATENCY, 1);
                        fmt.setInteger(MediaFormat.KEY_PRIORITY, 0);
                    }
                    mc.configure(fmt, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE);
                    Surface surface = mc.createInputSurface();
                    mc.start();
                    this.codec = mc;
                    this.codecSurface = surface;
                    this.activeCodecId = MediaFormat.MIMETYPE_VIDEO_HEVC.equals(mime)
                            ? CranDeskHostBridge.CODEC_HEVC
                            : CranDeskHostBridge.CODEC_H264;
                    this.cachedCsd = null;
                    startDrainThread(mc, activeCodecId);
                    Log.i(TAG, "Hardware encoder started: " + mime + " " + encWidth + "x" + encHeight
                            + "@" + fps + " lowLatency=" + lowLatency);
                    return surface;
                } catch (Exception e) {
                    lastErr = e;
                    Log.w(TAG, "Encoder candidate " + mime + " (lowLatency=" + lowLatency
                            + ") failed: " + e);
                    if (mc != null) {
                        try {
                            mc.release();
                        } catch (Exception ignored) {
                        }
                    }
                }
            }
        }
        throw lastErr != null ? lastErr : new IllegalStateException("No video encoder available");
    }

    private void startDrainThread(final MediaCodec mc, final int codecId) {
        drainThread = new Thread(() -> {
            MediaCodec.BufferInfo info = new MediaCodec.BufferInfo();
            while (!stopped && codec == mc) {
                int idx;
                try {
                    idx = mc.dequeueOutputBuffer(info, 25_000L);
                } catch (Exception e) {
                    break;
                }
                if (idx < 0) {
                    continue;
                }
                try {
                    ByteBuffer buf = mc.getOutputBuffer(idx);
                    if (buf != null && info.size > 0) {
                        buf.position(info.offset);
                        buf.limit(info.offset + info.size);
                        byte[] raw = new byte[info.size];
                        buf.get(raw);
                        boolean isConfig = (info.flags & MediaCodec.BUFFER_FLAG_CODEC_CONFIG) != 0;
                        boolean isKey = (info.flags & MediaCodec.BUFFER_FLAG_KEY_FRAME) != 0;
                        if (isConfig) {
                            cachedCsd = raw;
                        } else {
                            byte[] out = raw;
                            byte[] csd = cachedCsd;
                            if (isKey && csd != null && csd.length > 0 && !startsWith(raw, csd)) {
                                out = new byte[csd.length + raw.length];
                                System.arraycopy(csd, 0, out, 0, csd.length);
                                System.arraycopy(raw, 0, out, csd.length, raw.length);
                            }
                            CranDeskHostBridge.nativeOnVideoFrame(
                                    codecId,
                                    isKey,
                                    encWidth,
                                    encHeight,
                                    out,
                                    System.nanoTime());
                        }
                    }
                } catch (Exception e) {
                    Log.w(TAG, "drain buffer error", e);
                } finally {
                    try {
                        mc.releaseOutputBuffer(idx, false);
                    } catch (Exception ignored) {
                    }
                }
            }
        }, "crandesk-android-enc");
        drainThread.start();
    }

    private static boolean startsWith(byte[] data, byte[] prefix) {
        if (data.length < prefix.length) {
            return false;
        }
        for (int i = 0; i < prefix.length; i++) {
            if (data[i] != prefix[i]) {
                return false;
            }
        }
        return true;
    }

    private void stopVideoCodec() {
        MediaCodec mc = this.codec;
        this.codec = null;
        if (drainThread != null) {
            try {
                drainThread.join(250);
            } catch (InterruptedException ignored) {
            }
            drainThread = null;
        }
        if (mc != null) {
            try {
                mc.stop();
            } catch (Exception ignored) {
            }
            try {
                mc.release();
            } catch (Exception ignored) {
            }
        }
        if (codecSurface != null) {
            try {
                codecSurface.release();
            } catch (Exception ignored) {
            }
            codecSurface = null;
        }
    }

    private Surface startImageReader() {
        stopImageReader();
        imageThread = new HandlerThread("crandesk-android-rgba");
        imageThread.start();
        Handler handler = new Handler(imageThread.getLooper());
        ImageReader reader = ImageReader.newInstance(encWidth, encHeight, PixelFormat.RGBA_8888, 2);
        reader.setOnImageAvailableListener(r -> {
            if (stopped || videoMode) {
                return;
            }
            try (Image img = r.acquireLatestImage()) {
                if (img == null) {
                    return;
                }
                Image.Plane plane = img.getPlanes()[0];
                ByteBuffer bb = plane.getBuffer();
                int rowStride = plane.getRowStride();
                int w = img.getWidth();
                int h = img.getHeight();
                int total = rowStride * h;
                int avail = Math.min(total, bb.remaining());
                byte[] bytes = new byte[total];
                bb.get(bytes, 0, avail);
                lastRgbaW = w;
                lastRgbaH = h;
                lastRgbaStride = rowStride;
                lastRgbaBytes = bytes;
                CranDeskHostBridge.nativeOnRgbaFrame(w, h, rowStride, bytes, System.nanoTime());
            } catch (Exception e) {
                Log.w(TAG, "ImageReader frame failed", e);
            }
        }, handler);
        this.imageReader = reader;
        Log.i(TAG, "RGBA ImageReader active for Tiles mode: " + encWidth + "x" + encHeight);
        return reader.getSurface();
    }

    private void stopImageReader() {
        ImageReader r = this.imageReader;
        this.imageReader = null;
        if (r != null) {
            try {
                r.close();
            } catch (Exception ignored) {
            }
        }
        if (imageThread != null) {
            imageThread.quitSafely();
            imageThread = null;
        }
    }
}
