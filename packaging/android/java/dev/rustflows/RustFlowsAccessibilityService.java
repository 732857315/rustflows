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
    private static final long TAP_DURATION_MS = 48L;
    private static final Handler MAIN_HANDLER = new Handler(Looper.getMainLooper());
    private static final GestureResultCallback LOG_CALLBACK = new GestureResultCallback() {
        @Override
        public void onCancelled(GestureDescription gestureDescription) {
            Log.w(TAG, "dispatchGesture cancelled by system");
        }
    };
    private static volatile WeakReference<RustFlowsAccessibilityService> instance =
            new WeakReference<>(null);

    @Override
    protected void onServiceConnected() {
        super.onServiceConnected();
        instance = new WeakReference<>(this);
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

    public static boolean injectGlobalAction(int action) {
        RustFlowsAccessibilityService svc = instance.get();
        if (svc == null) {
            return false;
        }
        return svc.performGlobalAction(action);
    }

    /**
     * Appends {@code text} into the currently focused editable field using {@code ACTION_SET_TEXT}.
     */
    public static boolean injectText(String text) {
        RustFlowsAccessibilityService svc = instance.get();
        if (svc == null || text == null || text.isEmpty()) {
            return false;
        }
        AccessibilityNodeInfo focused = findFocusedInput(svc);
        if (focused == null) {
            return false;
        }
        try {
            String current = readEditableText(focused);
            String next = current + text;
            Bundle args = new Bundle();
            args.putCharSequence(AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE, next);
            boolean ok = focused.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, args);
            if (ok) {
                Bundle sel = new Bundle();
                sel.putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_START_INT, next.length());
                sel.putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_END_INT, next.length());
                focused.performAction(AccessibilityNodeInfo.ACTION_SET_SELECTION, sel);
            }
            return ok;
        } catch (RuntimeException e) {
            return false;
        } finally {
            recycleCompat(focused);
        }
    }

    /**
     * Removes the last Unicode code point from the currently focused editable field.
     */
    public static boolean injectBackspace() {
        RustFlowsAccessibilityService svc = instance.get();
        if (svc == null) {
            return false;
        }
        AccessibilityNodeInfo focused = findFocusedInput(svc);
        if (focused == null) {
            return false;
        }
        try {
            String current = readEditableText(focused);
            if (current.isEmpty()) {
                return true;
            }
            int cut = current.offsetByCodePoints(current.length(), -1);
            String next = current.substring(0, cut);
            Bundle args = new Bundle();
            args.putCharSequence(AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE, next);
            boolean ok = focused.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, args);
            if (ok) {
                Bundle sel = new Bundle();
                sel.putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_START_INT, next.length());
                sel.putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_END_INT, next.length());
                focused.performAction(AccessibilityNodeInfo.ACTION_SET_SELECTION, sel);
            }
            return ok;
        } catch (RuntimeException e) {
            return false;
        } finally {
            recycleCompat(focused);
        }
    }

    /**
     * Triggers IME Enter on API 30+, or appends a newline on multiline fields.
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
            if (focused.isMultiLine()) {
                String next = readEditableText(focused) + "\n";
                Bundle args = new Bundle();
                args.putCharSequence(
                        AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE, next);
                return focused.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, args);
            }
            return false;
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
            int selStart = Math.max(0, Math.min(len, focused.getTextSelectionStart()));
            int selEnd = Math.max(0, Math.min(len, focused.getTextSelectionEnd()));
            if (selStart > selEnd) {
                int tmp = selStart;
                selStart = selEnd;
                selEnd = tmp;
            }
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
