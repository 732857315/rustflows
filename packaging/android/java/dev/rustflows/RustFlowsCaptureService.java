package dev.rustflows;

import android.Manifest;
import android.app.Activity;
import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.Service;
import android.content.Context;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.content.pm.ServiceInfo;
import android.graphics.PixelFormat;
import android.graphics.Rect;
import android.hardware.display.DisplayManager;
import android.hardware.display.VirtualDisplay;
import android.media.AudioAttributes;
import android.media.AudioFormat;
import android.media.AudioPlaybackCaptureConfiguration;
import android.media.AudioRecord;
import android.media.Image;
import android.media.ImageReader;
import android.media.projection.MediaProjection;
import android.media.projection.MediaProjectionManager;
import android.os.Build;
import android.os.Handler;
import android.os.HandlerThread;
import android.os.IBinder;
import android.util.DisplayMetrics;
import android.util.Log;
import android.view.Display;
import android.view.WindowManager;

import java.nio.ByteBuffer;

/**
 * Foreground service hosting a {@link MediaProjection} + {@link ImageReader} pipeline and
 * forwarding RGBA_8888 frames directly to {@code librustflows.so} via JNI.
 */
public class RustFlowsCaptureService extends Service {
    static {
        System.loadLibrary("rustflows");
    }

    static final String EXTRA_RESULT_CODE = "result_code";
    static final String EXTRA_DATA = "data";

    private static final String TAG = "RustFlowsCapture";
    private static final String CHANNEL_ID = "rustflows_capture";
    private static final int NOTIFICATION_ID = 1001;
    // 保持 1920px 长边上限不降低文字锐度；性能收益全部来自 DirectByteBuffer 零拷贝 + 零分配 NV12 管线与帧率节流。
    private static final int MAX_CAPTURE_DIM = 1920;
    private static final int MAX_FRAME_DIM = 4096;
    private static final long ACTIVE_FRAME_INTERVAL_NS = 15_000_000L; // ~60 FPS 上限，避免 120Hz 空转浪费 CPU
    private static final long IDLE_FRAME_INTERVAL_NS = 330_000_000L;  // 无人观看时 3 FPS 省电保活
    private static final int AUDIO_SAMPLE_RATE = 48_000;
    private static final int AUDIO_CHUNK_SHORTS = 960 * 2; // 20ms stereo @ 48kHz

    private static native void nativeOnScreenFrame(byte[] rgba, int width, int height, int rowStride);

    private static native void nativeOnScreenFrameDirect(
            ByteBuffer rgba, int width, int height, int rowStride);

    private static native boolean nativeIsStreamingActive();

    private static native void nativeOnAudioPcm(short[] pcm);

    private static volatile boolean capturing = false;
    private static volatile boolean audioCapturing = false;
    private static volatile int displayWidth = 0;
    private static volatile int displayHeight = 0;
    private static volatile String lastError = "";

    private MediaProjection projection;
    private VirtualDisplay virtualDisplay;
    private ImageReader imageReader;
    private HandlerThread captureThread;
    private AudioRecord audioRecord;
    private Thread audioThread;
    private byte[] frameBuffer;
    private long lastFramePushNs = 0L;

    private final MediaProjection.Callback projectionCallback = new MediaProjection.Callback() {
        @Override
        public void onStop() {
            teardown();
            stopSelf();
        }

        @Override
        public void onCapturedContentResize(int width, int height) {
            if (width >= 2 && height >= 2) {
                resizeCaptureSurface(width, height);
            }
        }
    };

    public static boolean isCapturing() {
        return capturing;
    }

    public static boolean isAudioCapturing() {
        return audioCapturing;
    }

    public static int getDisplayWidth() {
        return displayWidth;
    }

    public static int getDisplayHeight() {
        return displayHeight;
    }

    public static String getLastError() {
        return lastError != null ? lastError : "";
    }

    static void clearLastError() {
        lastError = "";
    }

    static void recordError(String message) {
        lastError = message != null ? message : "";
    }

    private static int[] scaleCaptureDims(int rawW, int rawH) {
        int w = Math.max(2, rawW);
        int h = Math.max(2, rawH);
        int longEdge = Math.max(w, h);
        if (longEdge > MAX_CAPTURE_DIM) {
            double scale = (double) MAX_CAPTURE_DIM / (double) longEdge;
            w = (int) Math.round(w * scale);
            h = (int) Math.round(h * scale);
        }
        w = Math.max(2, Math.min(MAX_FRAME_DIM, w) & ~1);
        h = Math.max(2, Math.min(MAX_FRAME_DIM, h) & ~1);
        return new int[] {w, h};
    }

    public static void stopCapture(Context ctx) {
        if (ctx == null) {
            return;
        }
        try {
            ctx.stopService(new Intent(ctx, RustFlowsCaptureService.class));
        } catch (RuntimeException ignored) {
            // Ignore if the service is already stopped or context is no longer valid.
        }
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        try {
            startForegroundCompat();
        } catch (RuntimeException e) {
            Log.e(TAG, "startForegroundCompat failed", e);
            recordError("启动屏幕共享前台通知失败：" + e.getMessage());
            stopSelf();
            return START_NOT_STICKY;
        }

        if (intent == null) {
            stopSelf();
            return START_NOT_STICKY;
        }
        int resultCode = intent.getIntExtra(EXTRA_RESULT_CODE, Activity.RESULT_CANCELED);
        Intent data = readDataIntent(intent);
        if (resultCode != Activity.RESULT_OK || data == null) {
            recordError("系统未授予屏幕投射令牌，请重新点击授权");
            stopSelf();
            return START_NOT_STICKY;
        }

        teardown();

        MediaProjectionManager mpm =
                (MediaProjectionManager) getSystemService(Context.MEDIA_PROJECTION_SERVICE);
        if (mpm == null) {
            recordError("系统不支持 MediaProjection 屏幕投射");
            stopSelf();
            return START_NOT_STICKY;
        }

        MediaProjection mp;
        try {
            mp = mpm.getMediaProjection(resultCode, data);
        } catch (RuntimeException e) {
            Log.e(TAG, "getMediaProjection failed", e);
            recordError("获取系统 MediaProjection 失败：" + e.getMessage());
            stopSelf();
            return START_NOT_STICKY;
        }
        if (mp == null) {
            recordError("系统返回空的 MediaProjection，请重新授权");
            stopSelf();
            return START_NOT_STICKY;
        }

        DisplayMetrics dm = readDisplayMetrics();
        displayWidth = dm.widthPixels;
        displayHeight = dm.heightPixels;

        int[] scaled = scaleCaptureDims(dm.widthPixels, dm.heightPixels);
        int width = scaled[0];
        int height = scaled[1];

        HandlerThread thread = null;
        ImageReader reader = null;
        try {
            thread = new HandlerThread("rustflows-capture");
            thread.start();
            Handler handler = new Handler(thread.getLooper());
            mp.registerCallback(projectionCallback, handler);
            reader = ImageReader.newInstance(width, height, PixelFormat.RGBA_8888, 3);
            reader.setOnImageAvailableListener(this::onImageAvailable, handler);
            VirtualDisplay vd = mp.createVirtualDisplay(
                    "RustFlowsScreen",
                    width,
                    height,
                    dm.densityDpi,
                    DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR,
                    reader.getSurface(),
                    null,
                    handler);
            synchronized (this) {
                projection = mp;
                captureThread = thread;
                imageReader = reader;
                virtualDisplay = vd;
                capturing = true;
            }
            clearLastError();
            Log.i(TAG, "MediaProjection capture started: " + width + "x" + height
                    + " (display " + displayWidth + "x" + displayHeight + ")");
            maybeStartAudioCapture(mp);
        } catch (RuntimeException e) {
            Log.e(TAG, "createVirtualDisplay failed", e);
            recordError("创建虚拟屏幕采集管线失败：" + e.getMessage());
            synchronized (this) {
                projection = mp;
                captureThread = thread;
                imageReader = reader;
            }
            teardown();
            stopSelf();
            return START_NOT_STICKY;
        }
        return START_NOT_STICKY;
    }

    private void onImageAvailable(ImageReader reader) {
        Image image = null;
        try {
            image = reader.acquireLatestImage();
            if (image == null) {
                return;
            }
            long nowNs = System.nanoTime();
            boolean streaming = false;
            try {
                streaming = nativeIsStreamingActive();
            } catch (UnsatisfiedLinkError ignored) {
                streaming = true;
            }
            long minInterval = streaming ? ACTIVE_FRAME_INTERVAL_NS : IDLE_FRAME_INTERVAL_NS;
            if (lastFramePushNs != 0L && (nowNs - lastFramePushNs) < minInterval) {
                return;
            }
            Image.Plane[] planes = image.getPlanes();
            if (planes == null || planes.length == 0) {
                return;
            }
            Image.Plane plane = planes[0];
            ByteBuffer buffer = plane.getBuffer();
            if (buffer == null) {
                return;
            }
            int width = image.getWidth();
            int height = image.getHeight();
            int rowStride = plane.getRowStride();
            int remaining = buffer.remaining();
            long rowBytes = (long) width * 4L;
            long required = (long) rowStride * (height - 1) + rowBytes;
            if (width <= 0 || height <= 0 || rowStride < rowBytes || remaining < required) {
                return;
            }
            lastFramePushNs = nowNs;
            if (buffer.isDirect() && buffer.position() == 0) {
                nativeOnScreenFrameDirect(buffer, width, height, rowStride);
            } else {
                if (frameBuffer == null || frameBuffer.length < remaining) {
                    frameBuffer = new byte[remaining];
                }
                buffer.get(frameBuffer, 0, remaining);
                nativeOnScreenFrame(frameBuffer, width, height, rowStride);
            }
        } catch (IllegalStateException | UnsatisfiedLinkError ignored) {
            // Reader may be closing concurrently or native library may not be bound yet.
        } finally {
            if (image != null) {
                image.close();
            }
        }
    }

    private void startForegroundCompat() {
        Notification.Builder builder;
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            NotificationManager nm =
                    (NotificationManager) getSystemService(Context.NOTIFICATION_SERVICE);
            if (nm != null) {
                NotificationChannel channel = new NotificationChannel(
                        CHANNEL_ID, "Screen Capture", NotificationManager.IMPORTANCE_LOW);
                nm.createNotificationChannel(channel);
            }
            builder = new Notification.Builder(this, CHANNEL_ID);
        } else {
            builder = createLegacyNotificationBuilder();
        }
        Notification notification = builder
                .setContentTitle("RustFlows")
                .setContentText("Sharing screen")
                .setSmallIcon(android.R.drawable.ic_menu_view)
                .setOngoing(true)
                .build();
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            startForeground(
                    NOTIFICATION_ID,
                    notification,
                    ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION);
        } else {
            startForeground(NOTIFICATION_ID, notification);
        }
    }

    @SuppressWarnings("deprecation")
    private Notification.Builder createLegacyNotificationBuilder() {
        return new Notification.Builder(this);
    }

    @SuppressWarnings("deprecation")
    private static Intent readDataIntent(Intent intent) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            return intent.getParcelableExtra(EXTRA_DATA, Intent.class);
        }
        return intent.getParcelableExtra(EXTRA_DATA);
    }

    private DisplayMetrics readDisplayMetrics() {
        DisplayMetrics dm = new DisplayMetrics();
        WindowManager wm = (WindowManager) getSystemService(Context.WINDOW_SERVICE);
        if (wm != null) {
            try {
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                    Rect bounds = wm.getMaximumWindowMetrics().getBounds();
                    dm.widthPixels = bounds.width();
                    dm.heightPixels = bounds.height();
                    dm.densityDpi = getResources().getConfiguration().densityDpi;
                } else {
                    readLegacyDisplayMetrics(wm, dm);
                }
            } catch (RuntimeException ignored) {
                // Fall back to resource metrics below.
            }
        }
        if (dm.widthPixels <= 0 || dm.heightPixels <= 0) {
            dm.setTo(getResources().getDisplayMetrics());
        }
        if (dm.widthPixels <= 0 || dm.heightPixels <= 0) {
            dm.widthPixels = MAX_CAPTURE_DIM;
            dm.heightPixels = 720;
        }
        if (dm.densityDpi <= 0) {
            dm.densityDpi = DisplayMetrics.DENSITY_DEFAULT;
        }
        return dm;
    }

    @SuppressWarnings("deprecation")
    private static void readLegacyDisplayMetrics(WindowManager wm, DisplayMetrics dm) {
        Display display = wm.getDefaultDisplay();
        if (display != null) {
            display.getRealMetrics(dm);
        }
    }

    private void resizeCaptureSurface(int rawW, int rawH) {
        int[] scaled = scaleCaptureDims(rawW, rawH);
        int w = scaled[0];
        int h = scaled[1];
        synchronized (this) {
            if (!capturing || virtualDisplay == null || captureThread == null) {
                return;
            }
            if (imageReader != null && imageReader.getWidth() == w && imageReader.getHeight() == h) {
                return;
            }
            ImageReader oldReader = imageReader;
            try {
                Handler handler = new Handler(captureThread.getLooper());
                ImageReader next = ImageReader.newInstance(w, h, PixelFormat.RGBA_8888, 3);
                next.setOnImageAvailableListener(this::onImageAvailable, handler);
                virtualDisplay.resize(w, h, readDisplayMetrics().densityDpi);
                virtualDisplay.setSurface(next.getSurface());
                imageReader = next;
                displayWidth = rawW;
                displayHeight = rawH;
            } catch (RuntimeException ignored) {
                return;
            }
            if (oldReader != null) {
                try {
                    oldReader.setOnImageAvailableListener(null, null);
                    oldReader.close();
                } catch (RuntimeException ignored) {
                    // Best-effort cleanup.
                }
            }
        }
    }

    private void maybeStartAudioCapture(MediaProjection mp) {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) {
            return;
        }
        if (checkSelfPermission(Manifest.permission.RECORD_AUDIO) != PackageManager.PERMISSION_GRANTED) {
            return;
        }
        try {
            AudioPlaybackCaptureConfiguration cfg =
                    new AudioPlaybackCaptureConfiguration.Builder(mp)
                            .addMatchingUsage(AudioAttributes.USAGE_MEDIA)
                            .addMatchingUsage(AudioAttributes.USAGE_GAME)
                            .addMatchingUsage(AudioAttributes.USAGE_UNKNOWN)
                            .build();
            AudioFormat fmt = new AudioFormat.Builder()
                    .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                    .setSampleRate(AUDIO_SAMPLE_RATE)
                    .setChannelMask(AudioFormat.CHANNEL_IN_STEREO)
                    .build();
            int minBuf = AudioRecord.getMinBufferSize(
                    AUDIO_SAMPLE_RATE, AudioFormat.CHANNEL_IN_STEREO, AudioFormat.ENCODING_PCM_16BIT);
            int bufBytes = Math.max(minBuf * 2, AUDIO_CHUNK_SHORTS * 4);
            AudioRecord rec = new AudioRecord.Builder()
                    .setAudioFormat(fmt)
                    .setBufferSizeInBytes(bufBytes)
                    .setAudioPlaybackCaptureConfig(cfg)
                    .build();
            if (rec.getState() != AudioRecord.STATE_INITIALIZED) {
                rec.release();
                return;
            }
            rec.startRecording();
            Thread t = new Thread(() -> {
                short[] chunk = new short[AUDIO_CHUNK_SHORTS];
                while (audioCapturing) {
                    int n = rec.read(chunk, 0, chunk.length);
                    if (n <= 0) {
                        if (n < 0) {
                            break;
                        }
                        continue;
                    }
                    try {
                        if (n == chunk.length) {
                            nativeOnAudioPcm(chunk);
                        } else {
                            short[] slice = new short[n];
                            System.arraycopy(chunk, 0, slice, 0, n);
                            nativeOnAudioPcm(slice);
                        }
                    } catch (UnsatisfiedLinkError ignored) {
                        break;
                    }
                }
            }, "rustflows-audio-cap");
            synchronized (this) {
                audioRecord = rec;
                audioThread = t;
                audioCapturing = true;
            }
            t.start();
        } catch (RuntimeException ignored) {
            audioCapturing = false;
        }
    }

    private void teardown() {
        VirtualDisplay vd;
        ImageReader reader;
        MediaProjection mp;
        HandlerThread thread;
        AudioRecord rec;
        Thread aThread;
        synchronized (this) {
            capturing = false;
            audioCapturing = false;
            vd = virtualDisplay;
            virtualDisplay = null;
            reader = imageReader;
            imageReader = null;
            mp = projection;
            projection = null;
            thread = captureThread;
            captureThread = null;
            rec = audioRecord;
            audioRecord = null;
            aThread = audioThread;
            audioThread = null;
            frameBuffer = null;
        }
        if (rec != null) {
            try {
                rec.stop();
            } catch (RuntimeException ignored) {
                // Best-effort cleanup.
            }
            try {
                rec.release();
            } catch (RuntimeException ignored) {
                // Best-effort cleanup.
            }
        }
        if (aThread != null && Thread.currentThread() != aThread) {
            try {
                aThread.join(300L);
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
            }
        }
        if (vd != null) {
            try {
                vd.release();
            } catch (RuntimeException ignored) {
                // Best-effort cleanup.
            }
        }
        if (reader != null) {
            try {
                reader.setOnImageAvailableListener(null, null);
                reader.close();
            } catch (RuntimeException ignored) {
                // Best-effort cleanup.
            }
        }
        if (mp != null) {
            try {
                mp.unregisterCallback(projectionCallback);
            } catch (RuntimeException ignored) {
                // Best-effort cleanup.
            }
            try {
                mp.stop();
            } catch (RuntimeException ignored) {
                // Best-effort cleanup.
            }
        }
        if (thread != null) {
            thread.quitSafely();
            if (Thread.currentThread() != thread) {
                try {
                    thread.join(500L);
                } catch (InterruptedException e) {
                    Thread.currentThread().interrupt();
                }
            }
        }
    }

    @Override
    public void onDestroy() {
        teardown();
        displayWidth = 0;
        displayHeight = 0;
        super.onDestroy();
    }
}
