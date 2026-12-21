package dev.rustflows;

import java.util.ArrayList;
import java.util.List;

/**
 * Pure-Java real-time pointer stroke &amp; wheel scroll state machines used directly by
 * {@link RustFlowsAccessibilityService}. Kept free of {@code android.*} imports so the exact
 * production logic can be compiled and exercised deterministically on both Android and host JVM.
 */
final class LiveInputEngine {
    static final long TAP_DURATION_MS = 28L;
    static final long HOLD_START_DELAY_MS = 140L;
    static final long LIVE_STROKE_STEP_MS = 35L;
    static final long FINISH_STROKE_MS = 20L;
    static final float LIVE_TAP_SLOP_PX = 10f;
    static final float MIN_WAYPOINT_DIST_PX = 4f;
    static final int MAX_PENDING_WAYPOINTS = 24;

    static final long WHEEL_COOLDOWN_MS = 95L;
    static final long WHEEL_STALE_MS = 320L;
    static final int WHEEL_SWIPE_MS = 85;

    private LiveInputEngine() {}

    interface PointerSink {
        boolean dispatchTap(float x, float y, long durationMs);

        /** Starts a live {@code willContinue = true} stroke through {@code coords} ({@code [x0,y0,...]}). */
        boolean startLiveStroke(long gen, float[] coords, long durationMs);

        /** Continues the active stroke through {@code coords} ({@code [x0,y0,...]}). */
        boolean continueLiveStroke(long gen, float[] coords, long durationMs, boolean willContinue);

        void scheduleHoldTimer(long gen, long delayMs);

        void cancelHoldTimer();
    }

    interface WheelSink {
        boolean dispatchSwipe(float x1, float y1, float x2, float y2, int durationMs);

        void scheduleFlush(long flushGen, long delayMs);

        void cancelFlush();
    }

    /**
     * Real-time continuous touch controller:
     * <ul>
     *   <li>Quick press/release within {@value #LIVE_TAP_SLOP_PX}px &rarr; instant {@value #TAP_DURATION_MS}ms tap.</li>
     *   <li>Held still &ge; {@value #HOLD_START_DELAY_MS}ms &rarr; immediately begins a live
     *       {@code willContinue=true} touch-down while still held so Android triggers long-press
     *       before release (and seamlessly transitions into live drag if moved afterwards).</li>
     *   <li>Dragged past {@value #LIVE_TAP_SLOP_PX}px &rarr; immediately starts live stroke and
     *       records intermediate waypoints while in flight so rapid reversals inside 35ms and
     *       long S-curves are never flattened or truncated.</li>
     *   <li>Every stroke is tagged with a monotonic {@code activeGen}; stale {@code onCompleted}
     *       or {@code onCancelled} callbacks from an earlier drag are strictly ignored and can
     *       never clobber a subsequent drag.</li>
     * </ul>
     */
    static final class LivePointerController {
        private final Object lock = new Object();
        private long activeGen = 0L;
        private boolean pointerDown = false;
        private boolean strokeActive = false;
        private boolean strokeInFlight = false;
        private float downX = 0f;
        private float downY = 0f;
        private float currentX = 0f;
        private float currentY = 0f;
        private float strokeEndX = 0f;
        private float strokeEndY = 0f;
        private final ArrayList<float[]> pendingPts = new ArrayList<>();

        void reset() {
            synchronized (lock) {
                activeGen++;
                pointerDown = false;
                strokeActive = false;
                strokeInFlight = false;
                pendingPts.clear();
            }
        }

        boolean isStrokeActive() {
            synchronized (lock) {
                return strokeActive;
            }
        }

        long activeGeneration() {
            synchronized (lock) {
                return activeGen;
            }
        }

        boolean onPointerDown(float x, float y, PointerSink sink) {
            if (sink == null || !isValidCoord(x, y)) {
                return false;
            }
            sink.cancelHoldTimer();
            long finishGen = 0L;
            float[] finishCoords = null;
            long newGen;
            synchronized (lock) {
                if (strokeActive && !strokeInFlight) {
                    finishGen = activeGen;
                    finishCoords = buildSegmentCoordsLocked(currentX, currentY);
                    strokeActive = false;
                    strokeInFlight = false;
                    pendingPts.clear();
                } else {
                    // Advance generation immediately so any in-flight callback from the previous
                    // stroke becomes stale and cannot clear the new pointer session's state.
                    strokeActive = false;
                    strokeInFlight = false;
                    pendingPts.clear();
                }
                activeGen++;
                newGen = activeGen;
                pointerDown = true;
                downX = x;
                downY = y;
                currentX = x;
                currentY = y;
                strokeEndX = x;
                strokeEndY = y;
            }
            if (finishCoords != null) {
                sink.continueLiveStroke(finishGen, finishCoords, FINISH_STROKE_MS, false);
            }
            sink.scheduleHoldTimer(newGen, HOLD_START_DELAY_MS);
            return true;
        }

        boolean onPointerMove(float x, float y, PointerSink sink) {
            if (sink == null || !isValidCoord(x, y)) {
                return false;
            }
            boolean startNow = false;
            long gen = 0L;
            float[] startCoords = null;
            synchronized (lock) {
                if (!pointerDown) {
                    return true;
                }
                currentX = x;
                currentY = y;
                if (!strokeActive) {
                    float dx = x - downX;
                    float dy = y - downY;
                    if (dx * dx + dy * dy > LIVE_TAP_SLOP_PX * LIVE_TAP_SLOP_PX) {
                        strokeActive = true;
                        strokeInFlight = true;
                        strokeEndX = x;
                        strokeEndY = y;
                        pendingPts.clear();
                        gen = activeGen;
                        startCoords = new float[] {downX, downY, x, y};
                        startNow = true;
                    }
                } else {
                    appendPendingWaypointLocked(x, y);
                }
            }
            if (startNow) {
                sink.cancelHoldTimer();
                boolean ok = sink.startLiveStroke(gen, startCoords, LIVE_STROKE_STEP_MS);
                if (!ok) {
                    synchronized (lock) {
                        if (gen == activeGen) {
                            pointerDown = false;
                            strokeActive = false;
                            strokeInFlight = false;
                            pendingPts.clear();
                        }
                    }
                }
                return ok;
            }
            return true;
        }

        boolean onPointerUp(float x, float y, PointerSink sink) {
            if (sink == null) {
                reset();
                return false;
            }
            sink.cancelHoldTimer();
            if (!isValidCoord(x, y)) {
                cancel(sink);
                return false;
            }
            boolean doTap = false;
            boolean finishNow = false;
            long gen = 0L;
            float[] finishCoords = null;
            synchronized (lock) {
                if (!pointerDown && !strokeActive) {
                    return true;
                }
                currentX = x;
                currentY = y;
                pointerDown = false;
                if (!strokeActive) {
                    doTap = true;
                } else {
                    appendPendingWaypointLocked(x, y);
                    if (!strokeInFlight) {
                        gen = activeGen;
                        finishCoords = buildSegmentCoordsLocked(x, y);
                        strokeActive = false;
                        strokeInFlight = false;
                        pendingPts.clear();
                        finishNow = true;
                    }
                }
            }
            if (doTap) {
                return sink.dispatchTap(x, y, TAP_DURATION_MS);
            }
            if (finishNow) {
                return sink.continueLiveStroke(gen, finishCoords, FINISH_STROKE_MS, false);
            }
            return true;
        }

        void cancel(PointerSink sink) {
            if (sink != null) {
                sink.cancelHoldTimer();
            }
            boolean finishNow = false;
            long gen = 0L;
            float[] finishCoords = null;
            synchronized (lock) {
                pointerDown = false;
                if (strokeActive && !strokeInFlight && sink != null) {
                    gen = activeGen;
                    finishCoords = buildSegmentCoordsLocked(currentX, currentY);
                    finishNow = true;
                }
                activeGen++;
                strokeActive = false;
                strokeInFlight = false;
                pendingPts.clear();
            }
            if (finishNow) {
                sink.continueLiveStroke(gen, finishCoords, FINISH_STROKE_MS, false);
            }
        }

        void onHoldTimerFired(long gen, PointerSink sink) {
            if (sink == null) {
                return;
            }
            float[] coords = null;
            synchronized (lock) {
                if (gen != activeGen || !pointerDown || strokeActive) {
                    return;
                }
                strokeActive = true;
                strokeInFlight = true;
                strokeEndX = currentX;
                strokeEndY = currentY;
                pendingPts.clear();
                if (Math.abs(currentX - downX) > 0.5f || Math.abs(currentY - downY) > 0.5f) {
                    coords = new float[] {downX, downY, currentX, currentY};
                } else {
                    coords = new float[] {downX, downY};
                }
            }
            boolean ok = sink.startLiveStroke(gen, coords, LIVE_STROKE_STEP_MS);
            if (!ok) {
                synchronized (lock) {
                    if (gen == activeGen) {
                        pointerDown = false;
                        strokeActive = false;
                        strokeInFlight = false;
                        pendingPts.clear();
                    }
                }
            }
        }

        void onStrokeCompleted(long gen, PointerSink sink) {
            if (sink == null) {
                return;
            }
            boolean willContinue;
            float[] coords;
            synchronized (lock) {
                if (gen != activeGen) {
                    // Stale callback from an earlier gesture — ignore completely.
                    return;
                }
                strokeInFlight = false;
                if (!strokeActive) {
                    return;
                }
                coords = buildSegmentCoordsLocked(currentX, currentY);
                pendingPts.clear();
                if (!pointerDown) {
                    strokeActive = false;
                    willContinue = false;
                } else {
                    strokeEndX = currentX;
                    strokeEndY = currentY;
                    strokeInFlight = true;
                    willContinue = true;
                }
            }
            long duration = willContinue ? LIVE_STROKE_STEP_MS : FINISH_STROKE_MS;
            boolean ok = sink.continueLiveStroke(gen, coords, duration, willContinue);
            if (!ok && willContinue) {
                synchronized (lock) {
                    if (gen == activeGen) {
                        pointerDown = false;
                        strokeActive = false;
                        strokeInFlight = false;
                        pendingPts.clear();
                    }
                }
            }
        }

        void onStrokeCancelled(long gen) {
            synchronized (lock) {
                if (gen != activeGen) {
                    // Stale cancellation from a superseded drag — MUST NOT touch the new drag.
                    return;
                }
                // An aborted drag is terminal. Its later UP is not a tap.
                pointerDown = false;
                strokeActive = false;
                strokeInFlight = false;
                pendingPts.clear();
            }
        }

        private void appendPendingWaypointLocked(float x, float y) {
            int n = pendingPts.size();
            float prevX = n == 0 ? strokeEndX : pendingPts.get(n - 1)[0];
            float prevY = n == 0 ? strokeEndY : pendingPts.get(n - 1)[1];
            float dx = x - prevX;
            float dy = y - prevY;
            float distSq = dx * dx + dy * dy;
            if (distSq < 1f) {
                return;
            }
            boolean sharpTurn = false;
            if (n >= 1) {
                float pprevX = n >= 2 ? pendingPts.get(n - 2)[0] : strokeEndX;
                float pprevY = n >= 2 ? pendingPts.get(n - 2)[1] : strokeEndY;
                float vx1 = prevX - pprevX;
                float vy1 = prevY - pprevY;
                // Negative dot product means direction reversal or >90° corner — always record!
                sharpTurn = (vx1 * dx + vy1 * dy) < 0f;
            }
            if (sharpTurn || distSq >= MIN_WAYPOINT_DIST_PX * MIN_WAYPOINT_DIST_PX) {
                pendingPts.add(new float[] {x, y});
                if (pendingPts.size() > MAX_PENDING_WAYPOINTS) {
                    compactWaypointsLocked(MAX_PENDING_WAYPOINTS);
                }
            }
        }

        private void compactWaypointsLocked(int maxPoints) {
            int sz = pendingPts.size();
            if (sz <= maxPoints || maxPoints < 4) {
                return;
            }
            // Keep first, last, and uniformly spaced interior waypoints (never overwrite only the tail).
            ArrayList<float[]> out = new ArrayList<>(maxPoints);
            int lastIdx = sz - 1;
            out.add(pendingPts.get(0));
            int interior = maxPoints - 2;
            for (int i = 1; i <= interior; i++) {
                int srcIdx = (i * lastIdx) / (interior + 1);
                out.add(pendingPts.get(srcIdx));
            }
            out.add(pendingPts.get(lastIdx));
            pendingPts.clear();
            pendingPts.addAll(out);
        }

        private float[] buildSegmentCoordsLocked(float targetX, float targetY) {
            List<float[]> pts = new ArrayList<>(pendingPts.size() + 2);
            pts.add(new float[] {strokeEndX, strokeEndY});
            for (float[] p : pendingPts) {
                float[] prev = pts.get(pts.size() - 1);
                if (Math.abs(p[0] - prev[0]) > 0.5f || Math.abs(p[1] - prev[1]) > 0.5f) {
                    pts.add(p);
                }
            }
            float[] last = pts.get(pts.size() - 1);
            if (Math.abs(targetX - last[0]) > 0.5f || Math.abs(targetY - last[1]) > 0.5f) {
                pts.add(new float[] {targetX, targetY});
            }
            float[] flat = new float[pts.size() * 2];
            for (int i = 0; i < pts.size(); i++) {
                flat[i * 2] = pts.get(i)[0];
                flat[i * 2 + 1] = pts.get(i)[1];
            }
            return flat;
        }
    }

    /**
     * Coalescing wheel scroll engine with automatic timer tail flush and strict direction-reversal
     * isolation.
     */
    static final class WheelScrollController {
        private final Object lock = new Object();
        private long lastDispatchMs = -1L;
        private long lastInputMs = -1L;
        private int pendingDx = 0;
        private int pendingDy = 0;
        private float anchorX = 0f;
        private float anchorY = 0f;
        private int screenW = 0;
        private int screenH = 0;
        private boolean flushScheduled = false;
        private long flushGen = 0L;

        void reset() {
            synchronized (lock) {
                lastDispatchMs = -1L;
                lastInputMs = -1L;
                pendingDx = 0;
                pendingDy = 0;
                flushScheduled = false;
                flushGen++;
            }
        }

        boolean onWheelTick(
                long nowMs,
                float cx,
                float cy,
                int dx,
                int dy,
                int width,
                int height,
                WheelSink sink) {
            if (sink == null || width < 16 || height < 16 || (dx == 0 && dy == 0)) {
                return false;
            }
            boolean dispatchNow = false;
            int sendDx = 0;
            int sendDy = 0;
            boolean scheduleNow = false;
            long scheduleGen = 0L;
            long scheduleDelay = 0L;
            boolean cancelOldTimer = false;
            synchronized (lock) {
                if (lastInputMs >= 0L && (nowMs - lastInputMs) >= WHEEL_STALE_MS) {
                    pendingDx = 0;
                    pendingDy = 0;
                }
                boolean reversed =
                        (dx != 0 && pendingDx != 0 && Integer.signum(dx) != Integer.signum(pendingDx))
                                || (dy != 0
                                        && pendingDy != 0
                                        && Integer.signum(dy) != Integer.signum(pendingDy));
                if (reversed) {
                    pendingDx = 0;
                    pendingDy = 0;
                    if (flushScheduled) {
                        flushScheduled = false;
                        flushGen++;
                        cancelOldTimer = true;
                    }
                }
                lastInputMs = nowMs;
                pendingDx += dx;
                pendingDy += dy;
                anchorX = cx;
                anchorY = cy;
                screenW = width;
                screenH = height;
                long elapsed = lastDispatchMs < 0L ? WHEEL_COOLDOWN_MS : (nowMs - lastDispatchMs);
                if (lastDispatchMs < 0L || elapsed >= WHEEL_COOLDOWN_MS) {
                    sendDx = pendingDx;
                    sendDy = pendingDy;
                    pendingDx = 0;
                    pendingDy = 0;
                    lastDispatchMs = nowMs;
                    if (flushScheduled) {
                        flushScheduled = false;
                        flushGen++;
                        cancelOldTimer = true;
                    }
                    dispatchNow = true;
                } else if (!flushScheduled) {
                    flushScheduled = true;
                    flushGen++;
                    scheduleGen = flushGen;
                    scheduleDelay = Math.max(1L, WHEEL_COOLDOWN_MS - elapsed);
                    scheduleNow = true;
                }
            }
            if (cancelOldTimer) {
                sink.cancelFlush();
            }
            if (scheduleNow) {
                sink.scheduleFlush(scheduleGen, scheduleDelay);
            }
            if (dispatchNow) {
                return dispatchWheelSwipe(cx, cy, sendDx, sendDy, width, height, sink);
            }
            return true;
        }

        void onFlushTimerFired(long nowMs, long gen, WheelSink sink) {
            if (sink == null) {
                return;
            }
            int sendDx = 0;
            int sendDy = 0;
            float cx = 0f;
            float cy = 0f;
            int w = 0;
            int h = 0;
            long rescheduleDelay = 0L;
            long rescheduleGen = 0L;
            synchronized (lock) {
                if (gen != flushGen) {
                    return;
                }
                flushScheduled = false;
                if (pendingDx == 0 && pendingDy == 0) {
                    return;
                }
                if (lastInputMs >= 0L && (nowMs - lastInputMs) >= WHEEL_STALE_MS) {
                    pendingDx = 0;
                    pendingDy = 0;
                    return;
                }
                long elapsed = lastDispatchMs < 0L ? WHEEL_COOLDOWN_MS : (nowMs - lastDispatchMs);
                if (elapsed < WHEEL_COOLDOWN_MS) {
                    flushScheduled = true;
                    flushGen++;
                    rescheduleGen = flushGen;
                    rescheduleDelay = Math.max(1L, WHEEL_COOLDOWN_MS - elapsed);
                } else {
                    sendDx = pendingDx;
                    sendDy = pendingDy;
                    pendingDx = 0;
                    pendingDy = 0;
                    cx = anchorX;
                    cy = anchorY;
                    w = screenW;
                    h = screenH;
                    lastDispatchMs = nowMs;
                }
            }
            if (rescheduleDelay > 0L) {
                sink.scheduleFlush(rescheduleGen, rescheduleDelay);
            } else if (sendDx != 0 || sendDy != 0) {
                dispatchWheelSwipe(cx, cy, sendDx, sendDy, w, h, sink);
            }
        }
    }

    static float[] computeWheelSwipeSegment(
            float cx, float cy, int dx, int dy, int width, int height) {
        if (width < 16 || height < 16 || (dx == 0 && dy == 0)) {
            return null;
        }
        float maxX = Math.max(4f, width - 4f);
        float maxY = Math.max(4f, height - 4f);
        float minSpan = Math.max(72f, Math.min(200f, Math.min(width, height) * 0.14f));
        float maxSpanX = Math.max(160f, Math.min(560f, width * 0.42f));
        float maxSpanY = Math.max(180f, Math.min(720f, height * 0.42f));
        float stepX = Math.max(-maxSpanX, Math.min(maxSpanX, dx * 5.0f));
        float stepY = Math.max(-maxSpanY, Math.min(maxSpanY, dy * 5.0f));
        float mag = (float) Math.hypot(stepX, stepY);
        if (mag > 0.01f && mag < minSpan) {
            float boost = minSpan / mag;
            stepX = Math.max(-maxSpanX, Math.min(maxSpanX, stepX * boost));
            stepY = Math.max(-maxSpanY, Math.min(maxSpanY, stepY * boost));
        }
        float x1 = Math.max(4f, Math.min(maxX, cx));
        float y1 = Math.max(4f, Math.min(maxY, cy));
        float x2 = Math.max(4f, Math.min(maxX, x1 + stepX));
        float y2 = Math.max(4f, Math.min(maxY, y1 + stepY));
        if (Math.abs(stepY) >= 48f && Math.abs(y2 - y1) < 48f && height >= 160) {
            y1 = Math.max(4f, Math.min(maxY, height * 0.5f));
            y2 = Math.max(4f, Math.min(maxY, y1 + stepY));
        }
        if (Math.abs(stepX) >= 48f && Math.abs(x2 - x1) < 48f && width >= 160) {
            x1 = Math.max(4f, Math.min(maxX, width * 0.5f));
            x2 = Math.max(4f, Math.min(maxX, x1 + stepX));
        }
        float ddx = x2 - x1;
        float ddy = y2 - y1;
        if (ddx * ddx + ddy * ddy < 16f) {
            return null;
        }
        return new float[] {x1, y1, x2, y2};
    }

    private static boolean dispatchWheelSwipe(
            float cx, float cy, int dx, int dy, int width, int height, WheelSink sink) {
        float[] seg = computeWheelSwipeSegment(cx, cy, dx, dy, width, height);
        if (seg == null) {
            return false;
        }
        return sink.dispatchSwipe(seg[0], seg[1], seg[2], seg[3], WHEEL_SWIPE_MS);
    }

    static boolean isValidCoord(float x, float y) {
        return !Float.isNaN(x) && !Float.isNaN(y) && !Float.isInfinite(x) && !Float.isInfinite(y)
                && x >= 0f && y >= 0f;
    }
}
