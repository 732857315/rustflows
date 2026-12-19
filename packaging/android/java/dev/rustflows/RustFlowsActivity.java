package dev.rustflows;

import android.app.NativeActivity;
import android.content.Context;
import android.content.Intent;
import android.content.res.Configuration;
import android.graphics.Rect;
import android.media.projection.MediaProjectionManager;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.provider.Settings;
import android.util.DisplayMetrics;
import android.view.Display;
import android.view.WindowManager;

import java.io.File;
import java.io.IOException;
import java.lang.ref.WeakReference;

/**
 * Minimal {@link NativeActivity} subclass exposing Android / Meta Quest screen capture consent,
 * display dimensions, Accessibility Settings shortcut, and in-app APK installer launch via JNI.
 */
public class RustFlowsActivity extends NativeActivity {
    static {
        System.loadLibrary("rustflows");
    }

    private static final int REQ_MEDIA_PROJECTION = 0x5246;
    private static volatile WeakReference<RustFlowsActivity> current = new WeakReference<>(null);
    private static volatile int cachedWidth = 0;
    private static volatile int cachedHeight = 0;

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        current = new WeakReference<>(this);
        refreshDisplayMetrics();
    }

    @Override
    protected void onResume() {
        super.onResume();
        current = new WeakReference<>(this);
        refreshDisplayMetrics();
    }

    @Override
    public void onConfigurationChanged(Configuration newConfig) {
        super.onConfigurationChanged(newConfig);
        refreshDisplayMetrics();
    }

    @Override
    protected void onDestroy() {
        if (current.get() == this) {
            current = new WeakReference<>(null);
        }
        super.onDestroy();
    }

    private void refreshDisplayMetrics() {
        int w = 0;
        int h = 0;
        WindowManager wm = (WindowManager) getSystemService(Context.WINDOW_SERVICE);
        if (wm != null) {
            try {
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                    Rect bounds = wm.getMaximumWindowMetrics().getBounds();
                    w = bounds.width();
                    h = bounds.height();
                } else {
                    DisplayMetrics dm = readLegacyMetrics(wm);
                    w = dm.widthPixels;
                    h = dm.heightPixels;
                }
            } catch (RuntimeException ignored) {
                // Fall back to resource metrics below.
            }
        }
        if (w <= 0 || h <= 0) {
            DisplayMetrics dm = getResources().getDisplayMetrics();
            w = dm.widthPixels;
            h = dm.heightPixels;
        }
        if (w > 0 && h > 0) {
            cachedWidth = w;
            cachedHeight = h;
        }
    }

    @SuppressWarnings("deprecation")
    private static DisplayMetrics readLegacyMetrics(WindowManager wm) {
        DisplayMetrics dm = new DisplayMetrics();
        Display display = wm.getDefaultDisplay();
        if (display != null) {
            display.getRealMetrics(dm);
        }
        return dm;
    }

    public static int getDisplayWidth() {
        return cachedWidth;
    }

    public static int getDisplayHeight() {
        return cachedHeight;
    }

    /**
     * Prompts the user with the system screen-capture consent dialog on the UI thread.
     */
    @SuppressWarnings("deprecation")
    public static boolean requestScreenCapture() {
        final RustFlowsActivity act = current.get();
        if (act == null || act.isFinishing() || act.isDestroyed()) {
            return false;
        }
        final MediaProjectionManager mpm =
                (MediaProjectionManager) act.getSystemService(Context.MEDIA_PROJECTION_SERVICE);
        if (mpm == null) {
            return false;
        }
        act.runOnUiThread(() -> {
            if (act.isFinishing() || act.isDestroyed()) {
                return;
            }
            try {
                Intent intent = mpm.createScreenCaptureIntent();
                act.startActivityForResult(intent, REQ_MEDIA_PROJECTION);
            } catch (RuntimeException ignored) {
                // Ignore if the system cannot display the MediaProjection prompt.
            }
        });
        return true;
    }

    /**
     * Stops the active {@link RustFlowsCaptureService} foreground capture service if running.
     */
    public static void stopScreenCapture() {
        RustFlowsActivity act = current.get();
        if (act != null) {
            RustFlowsCaptureService.stopCapture(act);
        }
    }

    /**
     * Opens the system Accessibility Settings screen so the user can enable the gesture service.
     */
    public static boolean openAccessibilitySettings() {
        RustFlowsActivity act = current.get();
        if (act == null) {
            return false;
        }
        Intent intent = new Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS);
        intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
        try {
            act.startActivity(intent);
            return true;
        } catch (RuntimeException e) {
            return false;
        }
    }

    /**
     * Launches the Android / Horizon OS package installer for a verified APK inside
     * {@code <filesDir>/updates/}.
     *
     * @return {@code 1} if the installer was launched, {@code 2} if the system unknown-sources
     * settings screen was opened first, or {@code 0} on failure.
     */
    public static int installApk(String apkPath) {
        final RustFlowsActivity act = current.get();
        if (act == null || act.isFinishing() || act.isDestroyed() || apkPath == null) {
            return 0;
        }
        File target = new File(apkPath);
        File updatesDir = new File(act.getFilesDir(), "updates");
        String fileName;
        try {
            File canonicalDir = updatesDir.getCanonicalFile();
            File canonicalTarget = target.getCanonicalFile();
            File parent = canonicalTarget.getParentFile();
            if (parent == null
                    || !parent.equals(canonicalDir)
                    || !canonicalTarget.isFile()
                    || !canonicalTarget.getName().endsWith(".apk")) {
                return 0;
            }
            fileName = canonicalTarget.getName();
        } catch (IOException e) {
            return 0;
        }

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            try {
                if (!act.getPackageManager().canRequestPackageInstalls()) {
                    Intent perm = new Intent(
                            Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES,
                            Uri.parse("package:" + act.getPackageName()));
                    perm.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
                    act.startActivity(perm);
                    return 2;
                }
            } catch (RuntimeException ignored) {
                // Some Horizon OS / Android TV builds do not enforce or expose this screen; try direct install.
            }
        }

        Uri contentUri = new Uri.Builder()
                .scheme("content")
                .authority(RustFlowsApkProvider.AUTHORITY)
                .appendPath("updates")
                .appendPath(fileName)
                .build();
        Intent install = new Intent(Intent.ACTION_VIEW);
        install.setDataAndType(contentUri, "application/vnd.android.package-archive");
        install.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION | Intent.FLAG_ACTIVITY_NEW_TASK);
        try {
            act.startActivity(install);
            return 1;
        } catch (RuntimeException e) {
            return 0;
        }
    }

    @Override
    @SuppressWarnings("deprecation")
    protected void onActivityResult(int requestCode, int resultCode, Intent data) {
        super.onActivityResult(requestCode, resultCode, data);
        if (requestCode == REQ_MEDIA_PROJECTION && resultCode == RESULT_OK && data != null) {
            Intent svc = new Intent(this, RustFlowsCaptureService.class);
            svc.putExtra(RustFlowsCaptureService.EXTRA_RESULT_CODE, resultCode);
            svc.putExtra(RustFlowsCaptureService.EXTRA_DATA, data);
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                startForegroundService(svc);
            } else {
                startService(svc);
            }
        }
    }
}
