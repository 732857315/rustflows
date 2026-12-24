package dev.rustflows;

/**
 * Pure-Java touch gesture controller used directly by {@link RustFlowsPanelActivity}.
 *
 * <p>Guarantees whole-gesture invariants across both direct-touch and touchpad modes:
 * <ul>
 *   <li>Strict button down/up balance: {@code emitButton(1, false)} is ONLY emitted when
 *       {@code leftButtonDown} is true (touchpad cursor moves never emit orphan left releases).</li>
 *   <li>Single-finger movement beyond {@code tapSlopPx} permanently disqualifies two-finger
 *       right-click tap for the rest of the gesture (e.g. 50ms 70px move -> 2nd finger down -> lift
 *       never emits right-click).</li>
 *   <li>Two-finger scrolling permanently disqualifies two-finger right-click tap even if the
 *       second finger lifts and lands again within 320ms.</li>
 *   <li>Any {@code ACT_CANCEL} or external gesture cancellation cleanly releases any pressed left
 *       button and suppresses any compensating tap/click on subsequent lift.</li>
 *   <li>Normal stationary two-finger tap (&lt;=320ms, movement below slop, single entry into
 *       two-finger state) still reliably triggers right-click.</li>
 * </ul>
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

    // Whole-gesture state latches (cleared strictly on fresh ACT_DOWN).
    private boolean gestureActive;
    private boolean gestureCancelled;
    private boolean pointerMoved;
    private boolean leftButtonDown;
    private boolean multiTouchSeen;
    private boolean twoFingerActive;
    private boolean twoFingerScrolled;
    private boolean twoFingerTapEligible;

    private float trackpadX = 0.5f;
    private float trackpadY = 0.5f;

    void setTrackpadPos(float nx, float ny) {
        trackpadX = nx;
        trackpadY = ny;
    }

    boolean isLeftButtonDown() {
        return leftButtonDown;
    }

    /**
     * Releases any active left button press and marks the current gesture cancelled so no
     * compensating click can fire on focus loss, pause, or destroy.
     */
    void cancelActiveGesture(Callbacks cb) {
        if (leftButtonDown && cb != null) {
            cb.emitButton(1, false);
        }
        leftButtonDown = false;
        gestureActive = false;
        gestureCancelled = true;
        twoFingerActive = false;
        twoFingerTapEligible = false;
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
                // Defensive pairing: if OS ever starts a new gesture without a prior UP/CANCEL,
                // release any still-held button first.
                if (leftButtonDown) {
                    cb.emitButton(1, false);
                    leftButtonDown = false;
                }
                downX = lastX = x0;
                downY = lastY = y0;
                downAtMs = eventTimeMs;
                gestureActive = true;
                gestureCancelled = false;
                pointerMoved = false;
                multiTouchSeen = false;
                twoFingerActive = false;
                twoFingerScrolled = false;
                twoFingerTapEligible = false;
                if (!propTrackpad) {
                    float[] uv = cb.mapToRemoteNormalized(downX, downY);
                    trackpadX = uv[0];
                    trackpadY = uv[1];
                    cb.emitPointer(uv[0], uv[1]);
                }
                return true;

            case ACT_POINTER_DOWN:
                if (!gestureActive || gestureCancelled) {
                    return true;
                }
                // Release left button ONLY if it was actually pressed (never in touchpad mode).
                if (leftButtonDown) {
                    cb.emitButton(1, false);
                    leftButtonDown = false;
                }
                // Two-finger right-click tap is ONLY eligible on the first entry into 2-finger
                // state when the first finger has not moved/dragged and no prior scroll occurred.
                if (!multiTouchSeen
                        && pointerCount == 2
                        && !pointerMoved
                        && !twoFingerScrolled) {
                    twoFingerTapEligible = true;
                } else {
                    twoFingerTapEligible = false;
                }
                multiTouchSeen = true;
                twoFingerActive = pointerCount >= 2;
                twoFingerOriginX = lastX = x0;
                twoFingerOriginY = lastY = y0;
                return true;

            case ACT_POINTER_UP:
                if (!gestureActive || gestureCancelled) {
                    return true;
                }
                if (multiTouchSeen && pointerCount <= 2) {
                    // Second finger lifted: lock out scrolling and single-finger drag for the
                    // remainder of the gesture.
                    twoFingerActive = false;
                }
                return true;

            case ACT_MOVE: {
                if (!gestureActive || gestureCancelled) {
                    return true;
                }
                float dx = x0 - lastX;
                float dy = y0 - lastY;
                lastX = x0;
                lastY = y0;
                if (multiTouchSeen) {
                    if (!twoFingerActive || pointerCount < 2) {
                        return true;
                    }
                    float totalMove =
                            Math.max(
                                    Math.abs(x0 - twoFingerOriginX),
                                    Math.abs(y0 - twoFingerOriginY));
                    if (!twoFingerScrolled && totalMove >= Math.max(2f, twoFingerSlopPx)) {
                        twoFingerScrolled = true;
                        twoFingerTapEligible = false;
                    }
                    if (twoFingerScrolled && (Math.abs(dx) >= 1f || Math.abs(dy) >= 1f)) {
                        cb.emitWheel(Math.round(dx), Math.round(dy));
                    }
                    return true;
                }
                float dist = Math.max(Math.abs(x0 - downX), Math.abs(y0 - downY));
                if (dist > tapSlopPx) {
                    pointerMoved = true;
                    twoFingerTapEligible = false;
                }
                if (propTrackpad) {
                    if (pointerMoved) {
                        trackpadX = Math.max(
                                0f, Math.min(1f, trackpadX + dx / Math.max(1f, viewW) * 1.35f));
                        trackpadY = Math.max(
                                0f, Math.min(1f, trackpadY + dy / Math.max(1f, viewH) * 1.35f));
                        cb.emitPointer(trackpadX, trackpadY);
                    }
                } else {
                    if (pointerMoved && !leftButtonDown) {
                        leftButtonDown = true;
                        cb.emitButton(1, true);
                    }
                    if (leftButtonDown) {
                        float[] uv = cb.mapToRemoteNormalized(x0, y0);
                        trackpadX = uv[0];
                        trackpadY = uv[1];
                        cb.emitPointer(uv[0], uv[1]);
                    }
                }
                return true;
            }

            case ACT_CANCEL:
                cancelActiveGesture(cb);
                return true;

            case ACT_UP: {
                if (!gestureActive || gestureCancelled) {
                    if (leftButtonDown) {
                        cb.emitButton(1, false);
                        leftButtonDown = false;
                    }
                    gestureActive = false;
                    return true;
                }
                boolean wasMulti = multiTouchSeen;
                boolean canTwoFingerTap =
                        wasMulti
                                && twoFingerTapEligible
                                && !twoFingerScrolled
                                && !pointerMoved
                                && (eventTimeMs - downAtMs) <= TWO_FINGER_TAP_MAX_MS;
                boolean wasLeftDown = leftButtonDown;
                boolean wasMoved = pointerMoved;

                gestureActive = false;
                twoFingerActive = false;
                twoFingerTapEligible = false;

                if (wasLeftDown) {
                    leftButtonDown = false;
                    cb.emitButton(1, false);
                    return true;
                }
                if (wasMulti) {
                    if (canTwoFingerTap) {
                        cb.emitButton(2, true);
                        cb.emitButton(2, false);
                    }
                    return true;
                }
                if (!wasMoved) {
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
                return true;
            }

            default:
                return true;
        }
    }
}
