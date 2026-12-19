package dev.rustflows;

import android.app.Activity;
import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.Service;
import android.content.Context;
import android.content.Intent;
import android.content.pm.ServiceInfo;
import android.graphics.PixelFormat;
import android.graphics.Rect;
import android.hardware.display.DisplayManager;
import android.hardware.display.VirtualDisplay;
import android.media.Image;
import android.media.ImageReader;
import android.media.projection.MediaProjection;
import android.media.projection.MediaProjectionManager;
import android.os.Build;
import android.os.Handler;
import android.os.HandlerThread;
import android.os.IBinder;
import android.util.DisplayMetrics;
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

    private static final String CHANNEL_ID = "rustflows_capture";
    private static final int NOTIFICATION_ID = 1001;
    private static final int MAX_CAPTURE_WIDTH = 1280;
    private static final int MAX_FRAME_DIM = 4096;

    private static native void nativeOnScreenFrame(byte[] rgba, int width, int height, int rowStride);

    private static volatile boolean capturing = false;
    private static volatile int displayWidth = 0;
    private static volatile int displayHeight = 0;

    private MediaProjection projection;
    private VirtualDisplay virtualDisplay;
    private ImageReader imageReader;
    private HandlerThread captureThread;
    private byte[] frameBuffer;

    private final MediaProjection.Callback projectionCallback = new MediaProjection.Callback() {
        @Override
        public void onStop() {
            teardown();
            stopSelf();
        }
    };

    public static boolean isCapturing() {
        return capturing;
    }

    public static int getDisplayWidth() {
        return displayWidth;
    }

    public static int getDisplayHeight() {
        return displayHeight;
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
            stopSelf();
            return START_NOT_STICKY;
        }

        teardown();

        MediaProjectionManager mpm =
                (MediaProjectionManager) getSystemService(Context.MEDIA_PROJECTION_SERVICE);
        if (mpm == null) {
            stopSelf();
            return START_NOT_STICKY;
        }

        MediaProjection mp;
        try {
            mp = mpm.getMediaProjection(resultCode, data);
        } catch (RuntimeException e) {
            stopSelf();
            return START_NOT_STICKY;
        }
        if (mp == null) {
            stopSelf();
            return START_NOT_STICKY;
        }

        DisplayMetrics dm = readDisplayMetrics();
        displayWidth = dm.widthPixels;
        displayHeight = dm.heightPixels;

        int width = dm.widthPixels;
        int height = dm.heightPixels;
        if (width > MAX_CAPTURE_WIDTH) {
            height = (int) Math.round((double) height * MAX_CAPTURE_WIDTH / width);
            width = MAX_CAPTURE_WIDTH;
        }
        width = Math.max(2, Math.min(MAX_FRAME_DIM, width) & ~1);
        height = Math.max(2, Math.min(MAX_FRAME_DIM, height) & ~1);

        HandlerThread thread = null;
        ImageReader reader = null;
        try {
            thread = new HandlerThread("rustflows-capture");
            thread.start();
            Handler handler = new Handler(thread.getLooper());
            mp.registerCallback(projectionCallback, handler);
            reader = ImageReader.newInstance(width, height, PixelFormat.RGBA_8888, 2);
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
        } catch (RuntimeException e) {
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
            if (frameBuffer == null || frameBuffer.length < remaining) {
                frameBuffer = new byte[remaining];
            }
            buffer.get(frameBuffer, 0, remaining);
            nativeOnScreenFrame(frameBuffer, width, height, rowStride);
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
            dm.widthPixels = MAX_CAPTURE_WIDTH;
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

    private void teardown() {
        VirtualDisplay vd;
        ImageReader reader;
        MediaProjection mp;
        HandlerThread thread;
        synchronized (this) {
            capturing = false;
            vd = virtualDisplay;
            virtualDisplay = null;
            reader = imageReader;
            imageReader = null;
            mp = projection;
            projection = null;
            thread = captureThread;
            captureThread = null;
            frameBuffer = null;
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
