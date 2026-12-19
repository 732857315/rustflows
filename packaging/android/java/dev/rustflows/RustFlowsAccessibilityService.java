package dev.rustflows;

import android.accessibilityservice.AccessibilityService;
import android.accessibilityservice.GestureDescription;
import android.content.Intent;
import android.graphics.Path;
import android.view.accessibility.AccessibilityEvent;

import java.lang.ref.WeakReference;

/**
 * Minimal {@link AccessibilityService} for dispatching remote tap/swipe gestures and
 * global navigation actions when explicitly enabled by the user in system settings.
 */
public class RustFlowsAccessibilityService extends AccessibilityService {
    private static final long TAP_DURATION_MS = 25L;
    private static volatile WeakReference<RustFlowsAccessibilityService> instance =
            new WeakReference<>(null);

    @Override
    protected void onServiceConnected() {
        super.onServiceConnected();
        instance = new WeakReference<>(this);
    }

    @Override
    public void onAccessibilityEvent(AccessibilityEvent event) {
        // No-op: only used for gesture dispatch and global actions.
    }

    @Override
    public void onInterrupt() {
        // No-op.
    }

    @Override
    public boolean onUnbind(Intent intent) {
        if (instance.get() == this) {
            instance = new WeakReference<>(null);
        }
        return super.onUnbind(intent);
    }

    @Override
    public void onDestroy() {
        if (instance.get() == this) {
            instance = new WeakReference<>(null);
        }
        super.onDestroy();
    }

    public static boolean isServiceEnabled() {
        return instance.get() != null;
    }

    public static boolean injectTap(float x, float y) {
        RustFlowsAccessibilityService svc = instance.get();
        if (svc == null || !isValidCoord(x, y)) {
            return false;
        }
        Path path = new Path();
        path.moveTo(x, y);
        GestureDescription.StrokeDescription stroke =
                new GestureDescription.StrokeDescription(path, 0L, TAP_DURATION_MS);
        GestureDescription gesture = new GestureDescription.Builder().addStroke(stroke).build();
        try {
            return svc.dispatchGesture(gesture, null, null);
        } catch (IllegalArgumentException | IllegalStateException e) {
            return false;
        }
    }

    public static boolean injectSwipe(float x1, float y1, float x2, float y2, int durationMs) {
        RustFlowsAccessibilityService svc = instance.get();
        if (svc == null || !isValidCoord(x1, y1) || !isValidCoord(x2, y2)) {
            return false;
        }
        long duration = Math.max(1L, Math.min(durationMs, 60_000));
        Path path = new Path();
        path.moveTo(x1, y1);
        path.lineTo(x2, y2);
        GestureDescription.StrokeDescription stroke =
                new GestureDescription.StrokeDescription(path, 0L, duration);
        GestureDescription gesture = new GestureDescription.Builder().addStroke(stroke).build();
        try {
            return svc.dispatchGesture(gesture, null, null);
        } catch (IllegalArgumentException | IllegalStateException e) {
            return false;
        }
    }

    public static boolean injectGlobalAction(int action) {
        RustFlowsAccessibilityService svc = instance.get();
        if (svc == null) {
            return false;
        }
        return svc.performGlobalAction(action);
    }

    private static boolean isValidCoord(float x, float y) {
        return Float.isFinite(x) && Float.isFinite(y) && x >= 0.0f && y >= 0.0f;
    }
}
