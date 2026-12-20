package dev.rustflows;

/**
 * Pure-Java touch gesture controller used directly by {@link RustFlowsPanelActivity}.
 *
 * <p>Correctly distinguishes two-finger scroll vs stationary two-finger right-click tap, and stops
 * scrolling immediately once the second finger lifts ({@code ACTION_POINTER_UP}) so the remaining
 * finger never continues emitting accidental wheel ticks.
 */
final class PanelTouchController {
    static final int ACT_DOWN = 0;
    static final int ACT_UP = 1;
    static final int ACT_MOVE = 2;
    static final int ACT_CANCEL = 3;
    static final int ACT_POINTER_DOWN = 5;
    static final int ACT_POINTER_UP = 6;

    private static final long TWO_FINGER_TAP_MAX_MS = 320L;
    private static final long LONG_PRESS_RIGHT_CLICK_MS = 450L;

    interface Callbacks {
        float[] mapToRemoteNormalized(float x, float y);

        void emitPointer(float nx, float ny);

        void emitButton(int button, boolean pressed);

        void emitWheel(int dx, int dy);
    }

    private float downX;
    private float downY;
    private float lastX;
    private float lastY;
    private float twoFingerOriginX;
    private float twoFingerOriginY;
    private long downAtMs;
    private boolean dragging;
    private boolean twoFinger;
    private boolean twoFingerScrolled;
    private boolean twoFingerSettled;
    private float trackpadX = 0.5f;
    private float trackpadY = 0.5f;

    void setTrackpadPos(float nx, float ny) {
        trackpadX = nx;
        trackpadY = ny;
    }

    boolean onTouch(
            int actionMasked,
            int pointerCount,
            float x0,
            float y0,
            long eventTimeMs,
            float viewW,
            float viewH,
            float tapSlopPx,
            float twoFingerSlopPx,
            boolean propTrackpad,
            Callbacks cb) {
        switch (actionMasked) {
            case ACT_DOWN:
                downX = lastX = x0;
                downY = lastY = y0;
                downAtMs = eventTimeMs;
                dragging = false;
                twoFinger = false;
                twoFingerScrolled = false;
                twoFingerSettled = false;
                if (!propTrackpad) {
                    float[] uv = cb.mapToRemoteNormalized(downX, downY);
                    trackpadX = uv[0];
                    trackpadY = uv[1];
                    cb.emitPointer(uv[0], uv[1]);
                }
                return true;

            case ACT_POINTER_DOWN:
                if (dragging) {
                    cb.emitButton(1, false);
                    dragging = false;
                }
                twoFinger = true;
                twoFingerScrolled = false;
                twoFingerSettled = false;
                twoFingerOriginX = lastX = x0;
                twoFingerOriginY = lastY = y0;
                return true;

            case ACT_POINTER_UP:
                if (twoFinger && pointerCount <= 2) {
                    // Second finger lifted: lock out further scrolling until all fingers lift.
                    twoFingerSettled = true;
                }
                return true;

            case ACT_MOVE: {
                float dx = x0 - lastX;
                float dy = y0 - lastY;
                lastX = x0;
                lastY = y0;
                if (twoFinger) {
                    if (twoFingerSettled || pointerCount < 2) {
                        return true;
                    }
                    float totalMove =
                            Math.max(Math.abs(x0 - twoFingerOriginX), Math.abs(y0 - twoFingerOriginY));
                    if (!twoFingerScrolled && totalMove >= Math.max(2f, twoFingerSlopPx)) {
                        twoFingerScrolled = true;
                    }
                    if (twoFingerScrolled && (Math.abs(dx) >= 1f || Math.abs(dy) >= 1f)) {
                        cb.emitWheel(Math.round(dx), Math.round(dy));
                    }
                    return true;
                }
                float dist = Math.max(Math.abs(x0 - downX), Math.abs(y0 - downY));
                if (propTrackpad) {
                    if (dist > tapSlopPx) {
                        dragging = true;
                    }
                    if (dragging) {
                        trackpadX = Math.max(
                                0f, Math.min(1f, trackpadX + dx / Math.max(1f, viewW) * 1.35f));
                        trackpadY = Math.max(
                                0f, Math.min(1f, trackpadY + dy / Math.max(1f, viewH) * 1.35f));
                        cb.emitPointer(trackpadX, trackpadY);
                    }
                } else {
                    if (!dragging && dist > tapSlopPx) {
                        dragging = true;
                        cb.emitButton(1, true);
                    }
                    if (dragging) {
                        float[] uv = cb.mapToRemoteNormalized(x0, y0);
                        trackpadX = uv[0];
                        trackpadY = uv[1];
                        cb.emitPointer(uv[0], uv[1]);
                    }
                }
                return true;
            }

            case ACT_UP:
            case ACT_CANCEL:
                if (twoFinger) {
                    if (actionMasked == ACT_UP
                            && !twoFingerScrolled
                            && (eventTimeMs - downAtMs) <= TWO_FINGER_TAP_MAX_MS) {
                        cb.emitButton(2, true);
                        cb.emitButton(2, false);
                    }
                    twoFinger = false;
                    twoFingerScrolled = false;
                    twoFingerSettled = false;
                    dragging = false;
                    return true;
                }
                if (!propTrackpad && dragging) {
                    cb.emitButton(1, false);
                } else if (actionMasked == ACT_UP && !dragging) {
                    long held = eventTimeMs - downAtMs;
                    int btn = held >= LONG_PRESS_RIGHT_CLICK_MS ? 2 : 1;
                    if (propTrackpad) {
                        cb.emitPointer(trackpadX, trackpadY);
                    } else {
                        float[] uv = cb.mapToRemoteNormalized(x0, y0);
                        cb.emitPointer(uv[0], uv[1]);
                    }
                    cb.emitButton(btn, true);
                    cb.emitButton(btn, false);
                }
                dragging = false;
                return true;

            default:
                return true;
        }
    }
}
