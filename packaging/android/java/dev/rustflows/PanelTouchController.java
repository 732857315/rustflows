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
    private boolean active;
    private boolean dragging;
    private boolean leftPressed;
    private boolean tapCandidate;
    private float secondX;
    private float secondY;
    private boolean twoFinger;
    private boolean twoFingerScrolled;
    private boolean twoFingerSettled;
    private float trackpadX = 0.5f;
    private float trackpadY = 0.5f;

    void setTrackpadPos(float nx, float ny) {
        trackpadX = nx;
        trackpadY = ny;
    }

    /** Ignore all residual touches until Android starts a fresh gesture. */
    void cancelActiveGesture(Callbacks cb) {
        active = false;
        if (leftPressed) {
            leftPressed = false;
            cb.emitButton(1, false);
        }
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
        return onTouch(actionMasked, pointerCount, x0, y0, x0, y0, eventTimeMs,
                viewW, viewH, tapSlopPx, twoFingerSlopPx, propTrackpad, cb);
    }

    boolean onTouch(
            int actionMasked,
            int pointerCount,
            float x0,
            float y0,
            float x1,
            float y1,
            long eventTimeMs,
            float viewW,
            float viewH,
            float tapSlopPx,
            float twoFingerSlopPx,
            boolean propTrackpad,
            Callbacks cb) {
        if (actionMasked != ACT_DOWN && !active) {
            return true;
        }
        // Check both fingers even on POINTER_UP. A short swipe can have no MOVE at all.
        if (twoFinger && tapCandidate) {
            float slop = Math.max(2f, twoFingerSlopPx);
            boolean firstMoved = Math.abs(x0 - twoFingerOriginX) >= slop
                    || Math.abs(y0 - twoFingerOriginY) >= slop;
            if (pointerCount >= 2) {
                if (pointerCount != 2 || firstMoved || Math.abs(x1 - secondX) >= slop
                        || Math.abs(y1 - secondY) >= slop) {
                    tapCandidate = false;
                }
            } else if (firstMoved && (Math.abs(x0 - secondX) >= slop
                    || Math.abs(y0 - secondY) >= slop)) {
                // Either original contact can be the last one lifted.
                tapCandidate = false;
            }
        }
        switch (actionMasked) {
            case ACT_DOWN:
                cancelActiveGesture(cb);
                active = true;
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
                if (twoFinger) {
                    // Re-landing or a third contact cannot restart a right click.
                    tapCandidate = false;
                    twoFingerSettled = true;
                    return true;
                }
                tapCandidate = pointerCount == 2 && !dragging
                        && Math.max(Math.abs(x0 - downX), Math.abs(y0 - downY)) <= tapSlopPx;
                if (leftPressed) {
                    cb.emitButton(1, false);
                    leftPressed = false;
                }
                dragging = false;
                secondX = x1;
                secondY = y1;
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
                        leftPressed = true;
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

            case ACT_CANCEL:
                cancelActiveGesture(cb);
                return true;

            case ACT_UP:
                active = false;
                if (twoFinger) {
                    if (tapCandidate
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
                if (leftPressed) {
                    leftPressed = false;
                    cb.emitButton(1, false);
                } else if (!dragging && Math.max(Math.abs(x0 - downX), Math.abs(y0 - downY)) <= tapSlopPx) {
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

    /** Physical input state belongs to one panel and is updated on the UI thread. */
    static final class HeldInputs {
        interface Sink {
            void button(int number, boolean pressed);
            void key(int usage, boolean pressed);
        }

        private final Sink sink;
        private final java.util.BitSet keys = new java.util.BitSet();
        private int mouseButtons;
        private boolean waitForPress;

        HeldInputs(Sink sink) {
            this.sink = sink;
        }

        void key(int usage, boolean pressed, boolean repeat) {
            if ((!pressed || repeat) && !keys.get(usage)) return;
            keys.set(usage, pressed);
            sink.key(usage, pressed);
        }

        void mouse(int state, boolean freshPress) {
            if (waitForPress && !freshPress) return;
            waitForPress = false;
            // Android primary, secondary, tertiary, back and forward are bits 0 through 4.
            int changed = state ^ mouseButtons;
            mouseButtons = state;
            for (int i = 0; i < 5; i++) {
                int mask = 1 << i;
                if ((changed & mask) != 0) sink.button(i + 1, (state & mask) != 0);
            }
        }

        void cancelMouse() {
            mouse(0, true);
            waitForPress = true;
        }

        void releaseAll() {
            cancelMouse();
            for (int k = keys.nextSetBit(0); k >= 0; k = keys.nextSetBit(k + 1)) {
                sink.key(k, false);
            }
            keys.clear();
        }
    }
}
