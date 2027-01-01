package dev.rustflows;

import android.accessibilityservice.AccessibilityService;
import android.accessibilityservice.GestureDescription;
import android.content.Intent;
import android.graphics.Path;
import android.os.Build;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.util.Log;
import android.view.accessibility.AccessibilityEvent;
import android.view.accessibility.AccessibilityNodeInfo;

import java.lang.ref.WeakReference;

/**
 * Minimal {@link AccessibilityService} for dispatching remote tap/long-press/swipe gestures,
 * focused text input, and global navigation actions when explicitly enabled by the user.
 */
public class RustFlowsAccessibilityService extends AccessibilityService {
    private static final String TAG = "RustFlowsA11y";
    private static final long TAP_DURATION_MS = LiveInputEngine.TAP_DURATION_MS;
    private static final Handler MAIN_HANDLER = new Handler(Looper.getMainLooper());
    private static final GestureResultCallback LOG_CALLBACK = new GestureResultCallback() {
        @Override
        public void onCancelled(GestureDescription gestureDescription) {
            Log.w(TAG, "dispatchGesture cancelled by system");
        }
    };

    private static final LiveInputEngine.LivePointerController POINTER_CTRL =
            new LiveInputEngine.LivePointerController();
    private static final LiveInputEngine.WheelScrollController WHEEL_CTRL =
            new LiveInputEngine.WheelScrollController();
    private static final Object STROKE_OBJ_LOCK = new Object();
    private static long activeStrokeObjGen = 0L;
    private static GestureDescription.StrokeDescription activeStrokeObj = null;
    private static Runnable scheduledHoldRunnable = null;
    private static Runnable scheduledWheelRunnable = null;

    private static final LiveInputEngine.PointerSink POINTER_SINK =
            new LiveInputEngine.PointerSink() {
                @Override
                public boolean dispatchTap(float x, float y, long durationMs) {
                    return injectHold(x, y, durationMs);
                }

                @Override
                public boolean startLiveStroke(long gen, float[] coords, long durationMs) {
                    RustFlowsAccessibilityService svc = instance.get();
                    if (svc == null || coords == null || coords.length < 2) {
                        return false;
                    }
                    Path path = buildPath(coords);
                    try {
                        GestureDescription.StrokeDescription stroke =
                                new GestureDescription.StrokeDescription(path, 0L, durationMs, true);
                        GestureDescription gesture =
                                new GestureDescription.Builder().addStroke(stroke).build();
                        synchronized (STROKE_OBJ_LOCK) {
                            activeStrokeObjGen = gen;
                            activeStrokeObj = stroke;
                        }
                        boolean ok = svc.dispatchGesture(
                                gesture, makeLiveStrokeCallback(gen), MAIN_HANDLER);
                        if (!ok) {
                            synchronized (STROKE_OBJ_LOCK) {
                                if (activeStrokeObjGen == gen) {
                                    activeStrokeObj = null;
                                }
                            }
                        }
                        return ok;
                    } catch (IllegalArgumentException | IllegalStateException e) {
                        synchronized (STROKE_OBJ_LOCK) {
                            if (activeStrokeObjGen == gen) {
                                activeStrokeObj = null;
                            }
                        }
                        Log.w(TAG, "startLiveStroke failed: " + e.getMessage());
                        return false;
                    }
                }

                @Override
                public boolean continueLiveStroke(
                        long gen, float[] coords, long durationMs, boolean willContinue) {
                    RustFlowsAccessibilityService svc = instance.get();
                    if (svc == null || coords == null || coords.length < 2) {
                        return false;
                    }
                    GestureDescription.StrokeDescription prev;
                    synchronized (STROKE_OBJ_LOCK) {
                        if (activeStrokeObjGen != gen || activeStrokeObj == null) {
                            return false;
                        }
                        prev = activeStrokeObj;
                        if (!willContinue) {
                            activeStrokeObj = null;
                        }
                    }
                    Path path = buildPath(coords);
                    try {
                        GestureDescription.StrokeDescription next =
                                prev.continueStroke(path, 0L, durationMs, willContinue);
                        GestureDescription gesture =
                                new GestureDescription.Builder().addStroke(next).build();
                        if (willContinue) {
                            synchronized (STROKE_OBJ_LOCK) {
                                if (activeStrokeObjGen == gen) {
                                    activeStrokeObj = next;
                                }
                            }
                        }
                        GestureResultCallback cb =
                                willContinue ? makeLiveStrokeCallback(gen) : LOG_CALLBACK;
                        boolean ok = svc.dispatchGesture(gesture, cb, MAIN_HANDLER);
                        if (!ok && willContinue) {
                            synchronized (STROKE_OBJ_LOCK) {
                                if (activeStrokeObjGen == gen) {
                                    activeStrokeObj = null;
                                }
                            }
                        }
                        return ok;
                    } catch (IllegalArgumentException | IllegalStateException e) {
                        synchronized (STROKE_OBJ_LOCK) {
                            if (activeStrokeObjGen == gen) {
                                activeStrokeObj = null;
                            }
                        }
                        Log.w(TAG, "continueLiveStroke failed: " + e.getMessage());
                        return false;
                    }
                }

                @Override
                public void scheduleHoldTimer(long gen, long delayMs) {
                    Runnable r = () -> {
                        synchronized (RustFlowsAccessibilityService.class) {
                            POINTER_CTRL.onHoldTimerFired(gen, POINTER_SINK);
                        }
                    };
                    synchronized (STROKE_OBJ_LOCK) {
                        if (scheduledHoldRunnable != null) {
                            MAIN_HANDLER.removeCallbacks(scheduledHoldRunnable);
                        }
                        scheduledHoldRunnable = r;
                    }
                    MAIN_HANDLER.postDelayed(r, delayMs);
                }

                @Override
                public void cancelHoldTimer() {
                    synchronized (STROKE_OBJ_LOCK) {
                        if (scheduledHoldRunnable != null) {
                            MAIN_HANDLER.removeCallbacks(scheduledHoldRunnable);
                            scheduledHoldRunnable = null;
                        }
                    }
                }
            };

    private static final LiveInputEngine.WheelSink WHEEL_SINK =
            new LiveInputEngine.WheelSink() {
                @Override
                public boolean dispatchSwipe(
                        float x1, float y1, float x2, float y2, int durationMs) {
                    return injectSwipe(x1, y1, x2, y2, durationMs);
                }

                @Override
                public void scheduleFlush(long flushGen, long delayMs) {
                    Runnable r = () -> {
                        synchronized (RustFlowsAccessibilityService.class) {
                            WHEEL_CTRL.onFlushTimerFired(
                                    android.os.SystemClock.uptimeMillis(), flushGen, WHEEL_SINK);
                        }
                    };
                    synchronized (STROKE_OBJ_LOCK) {
                        if (scheduledWheelRunnable != null) {
                            MAIN_HANDLER.removeCallbacks(scheduledWheelRunnable);
                        }
                        scheduledWheelRunnable = r;
                    }
                    MAIN_HANDLER.postDelayed(r, delayMs);
                }

                @Override
                public void cancelFlush() {
                    synchronized (STROKE_OBJ_LOCK) {
                        if (scheduledWheelRunnable != null) {
                            MAIN_HANDLER.removeCallbacks(scheduledWheelRunnable);
                            scheduledWheelRunnable = null;
                        }
                    }
                }
            };

    private static Path buildPath(float[] coords) {
        Path path = new Path();
        path.moveTo(coords[0], coords[1]);
        for (int i = 2; i < coords.length; i += 2) {
            path.lineTo(coords[i], coords[i + 1]);
        }
        return path;
    }

    private static GestureResultCallback makeLiveStrokeCallback(final long gen) {
        return new GestureResultCallback() {
            @Override
            public void onCompleted(GestureDescription gestureDescription) {
                synchronized (RustFlowsAccessibilityService.class) {
                    POINTER_CTRL.onStrokeCompleted(gen, POINTER_SINK);
                }
            }

            @Override
            public void onCancelled(GestureDescription gestureDescription) {
                synchronized (STROKE_OBJ_LOCK) {
                    if (activeStrokeObjGen == gen) {
                        activeStrokeObj = null;
                    }
                }
                POINTER_CTRL.onStrokeCancelled(gen);
                Log.w(TAG, "live stroke gen=" + gen + " cancelled by system");
            }
        };
    }

    private static volatile WeakReference<RustFlowsAccessibilityService> instance =
            new WeakReference<>(null);

    // Input may arrive from JNI workers. Keep each controller transition and its dispatch
    // in the same critical section as a service switch, including delayed callbacks.
    private static synchronized void switchService(
            RustFlowsAccessibilityService owner, RustFlowsAccessibilityService next) {
        if (owner != null && instance.get() != owner) {
            return; // A superseded service can finish after its replacement connects.
        }
        POINTER_SINK.cancelHoldTimer();
        WHEEL_SINK.cancelFlush();
        // Invalidate callbacks already taken from the main queue. Never finish an old
        // gesture through the new service's connection.
        POINTER_CTRL.reset();
        WHEEL_CTRL.reset();
        synchronized (STROKE_OBJ_LOCK) {
            activeStrokeObj = null;
        }
        instance = new WeakReference<>(next);
    }

    @Override
    protected void onServiceConnected() {
        super.onServiceConnected();
        switchService(null, this);
        RustFlowsActivity.notifyAccessibilityStateChanged();
    }

    @Override
    public void onAccessibilityEvent(AccessibilityEvent event) {
        // No-op: only used for gesture dispatch, text input, and global actions.
    }

    @Override
    public void onInterrupt() {
        // No-op.
    }

    @Override
    public boolean onUnbind(Intent intent) {
        switchService(this, null);
        RustFlowsActivity.notifyAccessibilityStateChanged();
        return super.onUnbind(intent);
    }

    @Override
    public void onDestroy() {
        switchService(this, null);
        RustFlowsActivity.notifyAccessibilityStateChanged();
        super.onDestroy();
    }

    public static boolean isServiceEnabled() {
        return instance.get() != null;
    }

    public static boolean injectTap(float x, float y) {
        return injectHold(x, y, TAP_DURATION_MS);
    }

    public static boolean injectLongPress(float x, float y, int durationMs) {
        long duration = Math.max(300L, Math.min(durationMs, 3_000));
        return injectHold(x, y, duration);
    }

    private static boolean injectHold(float x, float y, long durationMs) {
        RustFlowsAccessibilityService svc = instance.get();
        if (svc == null || !isValidCoord(x, y)) {
            return false;
        }
        Path path = new Path();
        path.moveTo(x, y);
        GestureDescription.StrokeDescription stroke =
                new GestureDescription.StrokeDescription(path, 0L, durationMs);
        GestureDescription gesture = new GestureDescription.Builder().addStroke(stroke).build();
        try {
            return svc.dispatchGesture(gesture, LOG_CALLBACK, MAIN_HANDLER);
        } catch (IllegalArgumentException | IllegalStateException e) {
            Log.w(TAG, "injectHold failed: " + e.getMessage());
            return false;
        }
    }

    public static boolean injectSwipe(float x1, float y1, float x2, float y2, int durationMs) {
        RustFlowsAccessibilityService svc = instance.get();
        if (svc == null || !isValidCoord(x1, y1) || !isValidCoord(x2, y2)) {
            return false;
        }
        long duration = Math.max(40L, Math.min(durationMs, 60_000));
        Path path = new Path();
        path.moveTo(x1, y1);
        path.lineTo(x2, y2);
        GestureDescription.StrokeDescription stroke =
                new GestureDescription.StrokeDescription(path, 0L, duration);
        GestureDescription gesture = new GestureDescription.Builder().addStroke(stroke).build();
        try {
            return svc.dispatchGesture(gesture, LOG_CALLBACK, MAIN_HANDLER);
        } catch (IllegalArgumentException | IllegalStateException e) {
            Log.w(TAG, "injectSwipe failed: " + e.getMessage());
            return false;
        }
    }

    /**
     * Dispatches a smooth multi-point drag gesture where {@code coords} holds packed
     * {@code [x0, y0, x1, y1, ...]} screen coordinates.
     */
    public static boolean injectPath(float[] coords, int durationMs) {
        RustFlowsAccessibilityService svc = instance.get();
        if (svc == null || coords == null || coords.length < 4 || (coords.length & 1) != 0) {
            return false;
        }
        for (int i = 0; i < coords.length; i += 2) {
            if (!isValidCoord(coords[i], coords[i + 1])) {
                return false;
            }
        }
        long duration = Math.max(50L, Math.min(durationMs, 60_000));
        Path path = new Path();
        path.moveTo(coords[0], coords[1]);
        for (int i = 2; i < coords.length; i += 2) {
            path.lineTo(coords[i], coords[i + 1]);
        }
        GestureDescription.StrokeDescription stroke =
                new GestureDescription.StrokeDescription(path, 0L, duration);
        GestureDescription gesture = new GestureDescription.Builder().addStroke(stroke).build();
        try {
            return svc.dispatchGesture(gesture, LOG_CALLBACK, MAIN_HANDLER);
        } catch (IllegalArgumentException | IllegalStateException e) {
            Log.w(TAG, "injectPath failed: " + e.getMessage());
            return false;
        }
    }

    /**
     * Live pointer press delegated to {@link LiveInputEngine.LivePointerController}.
     */
    public static synchronized boolean onPointerDown(float x, float y) {
        if (instance.get() == null) {
            return false;
        }
        return POINTER_CTRL.onPointerDown(x, y, POINTER_SINK);
    }

    /**
     * Live pointer move while button is held delegated to {@link LiveInputEngine.LivePointerController}.
     */
    public static synchronized boolean onPointerMove(float x, float y) {
        if (instance.get() == null) {
            return false;
        }
        return POINTER_CTRL.onPointerMove(x, y, POINTER_SINK);
    }

    /**
     * Live pointer release delegated to {@link LiveInputEngine.LivePointerController}.
     */
    public static synchronized boolean onPointerUp(float x, float y) {
        if (instance.get() == null) {
            cancelPointer();
            return false;
        }
        return POINTER_CTRL.onPointerUp(x, y, POINTER_SINK);
    }

    public static synchronized void cancelPointer() {
        POINTER_CTRL.cancel(POINTER_SINK);
        synchronized (STROKE_OBJ_LOCK) {
            activeStrokeObj = null;
        }
    }

    /**
     * Coalesces high-rate wheel/trackpad scroll ticks with automatic tail flushing and direction-reversal
     * isolation via {@link LiveInputEngine.WheelScrollController}.
     */
    public static synchronized boolean injectWheelTick(
            float cx, float cy, int dx, int dy, int width, int height) {
        if (instance.get() == null) {
            return false;
        }
        return WHEEL_CTRL.onWheelTick(
                android.os.SystemClock.uptimeMillis(), cx, cy, dx, dy, width, height, WHEEL_SINK);
    }

    public static boolean injectGlobalAction(int action) {
        RustFlowsAccessibilityService svc = instance.get();
        if (svc == null) {
            return false;
        }
        return svc.performGlobalAction(action);
    }

    /** Insert at the caret, replacing a selection if present. */
    public static boolean injectText(String text) {
        return text != null && !text.isEmpty() && editFocusedText(text);
    }

    /** Delete the selection or the previous Unicode code point. */
    public static boolean injectBackspace() {
        return editFocusedText(null);
    }

    private static boolean editFocusedText(String insertion) {
        RustFlowsAccessibilityService svc = instance.get();
        if (svc == null) {
            return false;
        }
        AccessibilityNodeInfo focused = findFocusedInput(svc);
        if (focused == null) {
            return false;
        }
        try {
            return editText(focused, insertion);
        } catch (RuntimeException e) {
            return false;
        } finally {
            recycleCompat(focused);
        }
    }

    // Android reports UTF-16 offsets, with -1 when the editor exposes no selection.
    private static int[] selection(AccessibilityNodeInfo node, String current) {
        int a = node.getTextSelectionStart();
        int b = node.getTextSelectionEnd();
        int len = current.length();
        if (a < 0 || b < 0) {
            return new int[]{len, len};
        }
        int start = Math.min(Math.min(a, b), len);
        int end = Math.min(Math.max(a, b), len);
        // A stale caret between surrogate halves must never produce malformed text.
        boolean collapsed = start == end;
        if (splitsPair(current, end)) {
            end++;
        }
        if (collapsed) {
            start = end;
        } else if (splitsPair(current, start)) {
            start--;
        }
        return new int[]{start, end};
    }

    private static boolean splitsPair(String text, int pos) {
        return pos > 0 && pos < text.length()
                && Character.isSurrogatePair(text.charAt(pos - 1), text.charAt(pos));
    }

    private static boolean editText(AccessibilityNodeInfo node, String insertion) {
        String current = readEditableText(node);
        int[] range = selection(node, current);
        int start = range[0], end = range[1];
        if (insertion == null) {
            if (start == end) {
                if (start == 0) {
                    return true;
                }
                start = current.offsetByCodePoints(start, -1);
            }
            insertion = "";
        }
        String next = current.substring(0, start) + insertion + current.substring(end);
        return replaceEditableText(node, next, start + insertion.length());
    }

    /**
     * Triggers IME Enter on API 30+, or inserts a newline at the selection on multiline fields.
     */
    public static boolean injectEnter() {
        RustFlowsAccessibilityService svc = instance.get();
        if (svc == null) {
            return false;
        }
        AccessibilityNodeInfo focused = findFocusedInput(svc);
        if (focused == null) {
            return false;
        }
        try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                if (focused.performAction(
                        AccessibilityNodeInfo.AccessibilityAction.ACTION_IME_ENTER.getId())) {
                    return true;
                }
            }
            return focused.isMultiLine() && editText(focused, "\n");
        } catch (RuntimeException e) {
            return false;
        } finally {
            recycleCompat(focused);
        }
    }

    /**
     * Performs rich editing and cursor navigation actions on the focused editable field:
     * 2=Delete, 3=SelectAll, 4=Copy, 5=Paste, 6=Cut, 8=Home, 9=End, 10=Left, 11=Right, 12=Tab.
     */
    public static boolean injectEditAction(int op) {
        RustFlowsAccessibilityService svc = instance.get();
        if (svc == null) {
            return false;
        }
        if (op == 12) {
            return injectText("    ");
        }
        AccessibilityNodeInfo focused = findFocusedInput(svc);
        if (focused == null) {
            return false;
        }
        try {
            String cur = readEditableText(focused);
            int len = cur.length();
            int[] range = selection(focused, cur);
            int selStart = range[0], selEnd = range[1];
            switch (op) {
                case 2: { // Delete forward
                    if (selStart < selEnd) {
                        String next = cur.substring(0, selStart) + cur.substring(selEnd);
                        return replaceEditableText(focused, next, selStart);
                    } else if (selEnd < len) {
                        int cut = cur.offsetByCodePoints(selEnd, 1);
                        String next = cur.substring(0, selEnd) + cur.substring(cut);
                        return replaceEditableText(focused, next, selEnd);
                    }
                    return true;
                }
                case 3: { // Select all
                    Bundle sel = new Bundle();
                    sel.putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_START_INT, 0);
                    sel.putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_END_INT, len);
                    return focused.performAction(AccessibilityNodeInfo.ACTION_SET_SELECTION, sel);
                }
                case 4: // Copy
                    return focused.performAction(AccessibilityNodeInfo.ACTION_COPY);
                case 5: // Paste
                    return focused.performAction(AccessibilityNodeInfo.ACTION_PASTE);
                case 6: // Cut
                    return focused.performAction(AccessibilityNodeInfo.ACTION_CUT);
                case 8: { // Home
                    Bundle sel = new Bundle();
                    sel.putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_START_INT, 0);
                    sel.putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_END_INT, 0);
                    return focused.performAction(AccessibilityNodeInfo.ACTION_SET_SELECTION, sel);
                }
                case 9: { // End
                    Bundle sel = new Bundle();
                    sel.putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_START_INT, len);
                    sel.putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_END_INT, len);
                    return focused.performAction(AccessibilityNodeInfo.ACTION_SET_SELECTION, sel);
                }
                case 10: { // Left
                    int pos = selStart > 0 ? cur.offsetByCodePoints(selStart, -1) : 0;
                    Bundle sel = new Bundle();
                    sel.putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_START_INT, pos);
                    sel.putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_END_INT, pos);
                    return focused.performAction(AccessibilityNodeInfo.ACTION_SET_SELECTION, sel);
                }
                case 11: { // Right
                    int pos = selEnd < len ? cur.offsetByCodePoints(selEnd, 1) : len;
                    Bundle sel = new Bundle();
                    sel.putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_START_INT, pos);
                    sel.putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_END_INT, pos);
                    return focused.performAction(AccessibilityNodeInfo.ACTION_SET_SELECTION, sel);
                }
                default:
                    return false;
            }
        } catch (RuntimeException e) {
            return false;
        } finally {
            recycleCompat(focused);
        }
    }

    private static boolean replaceEditableText(
            AccessibilityNodeInfo node, String next, int caret) {
        Bundle args = new Bundle();
        args.putCharSequence(AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE, next);
        boolean ok = node.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, args);
        if (ok) {
            int pos = Math.max(0, Math.min(next.length(), caret));
            Bundle sel = new Bundle();
            sel.putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_START_INT, pos);
            sel.putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_END_INT, pos);
            node.performAction(AccessibilityNodeInfo.ACTION_SET_SELECTION, sel);
        }
        return ok;
    }

    private static AccessibilityNodeInfo findFocusedInput(RustFlowsAccessibilityService svc) {
        AccessibilityNodeInfo root = svc.getRootInActiveWindow();
        if (root == null) {
            return null;
        }
        try {
            AccessibilityNodeInfo node = root.findFocus(AccessibilityNodeInfo.FOCUS_INPUT);
            if (node != null && node.isEditable()) {
                return node;
            }
            if (node != null) {
                recycleCompat(node);
            }
            return null;
        } finally {
            recycleCompat(root);
        }
    }

    private static String readEditableText(AccessibilityNodeInfo node) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O && node.isShowingHintText()) {
            return "";
        }
        CharSequence cs = node.getText();
        return cs == null ? "" : cs.toString();
    }

    @SuppressWarnings("deprecation")
    private static void recycleCompat(AccessibilityNodeInfo node) {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            node.recycle();
        }
    }

    private static boolean isValidCoord(float x, float y) {
        return Float.isFinite(x) && Float.isFinite(y) && x >= 0.0f && y >= 0.0f;
    }
}
