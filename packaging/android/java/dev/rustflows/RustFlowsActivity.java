package dev.rustflows;

import android.app.NativeActivity;
import android.content.Context;
import android.content.Intent;
import android.media.projection.MediaProjectionManager;
import android.os.Build;
import android.os.Bundle;
import android.provider.Settings;

import java.lang.ref.WeakReference;

/**
 * Minimal {@link NativeActivity} subclass exposing the official Android / Meta Quest
 * {@code MediaProjection} consent dialog and Accessibility Settings shortcut to Rust via JNI.
 */
public class RustFlowsActivity extends NativeActivity {
    static {
        System.loadLibrary("rustflows");
    }

    private static final int REQ_MEDIA_PROJECTION = 0x5246;
    private static volatile WeakReference<RustFlowsActivity> current = new WeakReference<>(null);

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        current = new WeakReference<>(this);
    }

    @Override
    protected void onResume() {
        super.onResume();
        current = new WeakReference<>(this);
    }

    @Override
    protected void onDestroy() {
        if (current.get() == this) {
            current = new WeakReference<>(null);
        }
        super.onDestroy();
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
