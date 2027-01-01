package dev.rustflows;

import java.nio.ByteBuffer;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;

/**
 * Direct host-JVM regression tests executing the exact production Java controllers
 * ({@link LiveInputEngine}, {@link PanelTouchController}, {@link AccessibilitySupport}, &amp;
 * {@link PanelFrameConverter}) compiled into the Android/Quest APK.
 */
public final class InputEngineTest {
    private static void check(boolean cond, String msg) {
        if (!cond) {
            throw new AssertionError("FAILED: " + msg);
        }
    }

    private static final class RecordingPointerSink implements LiveInputEngine.PointerSink {
        final List<String> events = new ArrayList<>();
        final List<float[]> segmentCoords = new ArrayList<>();
        final List<Boolean> segmentContinues = new ArrayList<>();
        boolean acceptStart = true;
        boolean acceptContinue = true;
        long scheduledHoldGen = -1L;
        long scheduledHoldDelay = -1L;

        @Override
        public boolean dispatchTap(float x, float y, long durationMs) {
            events.add("tap:" + Math.round(x) + "," + Math.round(y) + ":" + durationMs);
            return true;
        }

        @Override
        public boolean startLiveStroke(long gen, float[] coords, long durationMs) {
            events.add("start:g" + gen + ":pts=" + (coords.length / 2));
            segmentCoords.add(coords.clone());
            segmentContinues.add(true);
            return acceptStart;
        }

        @Override
        public boolean continueLiveStroke(
                long gen, float[] coords, long durationMs, boolean willContinue) {
            events.add("cont:g" + gen + ":pts=" + (coords.length / 2) + ":c=" + willContinue);
            segmentCoords.add(coords.clone());
            segmentContinues.add(willContinue);
            return acceptContinue;
        }

        @Override
        public void scheduleHoldTimer(long gen, long delayMs) {
            scheduledHoldGen = gen;
            scheduledHoldDelay = delayMs;
        }

        @Override
        public void cancelHoldTimer() {
            scheduledHoldGen = -1L;
        }
    }

    private static final class RecordingWheelSink implements LiveInputEngine.WheelSink {
        final List<float[]> swipes = new ArrayList<>();
        long scheduledGen = -1L;
        long scheduledDelay = -1L;

        @Override
        public boolean dispatchSwipe(float x1, float y1, float x2, float y2, int durationMs) {
            swipes.add(new float[] {x1, y1, x2, y2, durationMs});
            return true;
        }

        @Override
        public void scheduleFlush(long flushGen, long delayMs) {
            scheduledGen = flushGen;
            scheduledDelay = delayMs;
        }

        @Override
        public void cancelFlush() {
            scheduledGen = -1L;
        }
    }

    private static final class RecordingPanelCallbacks implements PanelTouchController.Callbacks {
        final List<String> events = new ArrayList<>();
        int wheelCount = 0;
        int rightClickPresses = 0;
        final int[] buttonDepth = new int[8];
        int orphanReleases = 0;
        int leftPresses = 0;
        int leftReleases = 0;

        @Override
        public float[] mapToRemoteNormalized(float x, float y) {
            return new float[] {x / 1000f, y / 1000f};
        }

        @Override
        public void emitPointer(float nx, float ny) {
            events.add("ptr:" + Math.round(nx * 1000) + "," + Math.round(ny * 1000));
        }

        @Override
        public void emitButton(int button, boolean pressed) {
            events.add("btn:" + button + ":" + pressed);
            if (button >= 0 && button < buttonDepth.length) {
                if (pressed) {
                    buttonDepth[button]++;
                } else {
                    if (buttonDepth[button] <= 0) {
                        orphanReleases++;
                    } else {
                        buttonDepth[button]--;
                    }
                }
            }
            if (button == 1) {
                if (pressed) {
                    leftPresses++;
                } else {
                    leftReleases++;
                }
            }
            if (button == 2 && pressed) {
                rightClickPresses++;
            }
        }

        @Override
        public void emitWheel(int dx, int dy) {
            wheelCount++;
            events.add("wheel:" + dx + "," + dy);
        }

        void assertBalanced(String context) {
            check(orphanReleases == 0, context + ": orphan button releases=" + orphanReleases + " events=" + events);
            for (int b = 0; b < buttonDepth.length; b++) {
                check(buttonDepth[b] == 0, context + ": stuck button " + b + " depth=" + buttonDepth[b] + " events=" + events);
            }
        }
    }

    // 1. Panel: 200ms two-finger scroll MUST NOT emit right-click on release.
    private static void testPanelTwoFingerScrollNoRightClick() {
        PanelTouchController ctrl = new PanelTouchController();
        RecordingPanelCallbacks cb = new RecordingPanelCallbacks();
        ctrl.onTouch(PanelTouchController.ACT_DOWN, 1, 500, 500, 1000, 1000, 1000, 16, 6, false, cb);
        ctrl.onTouch(PanelTouchController.ACT_POINTER_DOWN, 2, 500, 500, 1010, 1000, 1000, 16, 6, false, cb);
        ctrl.onTouch(PanelTouchController.ACT_MOVE, 2, 500, 560, 1080, 1000, 1000, 16, 6, false, cb);
        ctrl.onTouch(PanelTouchController.ACT_MOVE, 2, 500, 620, 1160, 1000, 1000, 16, 6, false, cb);
        ctrl.onTouch(PanelTouchController.ACT_POINTER_UP, 2, 500, 620, 1180, 1000, 1000, 16, 6, false, cb);
        // After lifting 2nd finger, moving the remaining 1st finger MUST NOT emit more wheel events.
        int wheelsBeforeSingleMove = cb.wheelCount;
        ctrl.onTouch(PanelTouchController.ACT_MOVE, 1, 500, 740, 1190, 1000, 1000, 16, 6, false, cb);
        check(cb.wheelCount == wheelsBeforeSingleMove,
                "single remaining finger after POINTER_UP must not continue scrolling");
        ctrl.onTouch(PanelTouchController.ACT_UP, 1, 500, 740, 1200, 1000, 1000, 16, 6, false, cb);
        check(cb.wheelCount == 2, "expected 2 wheel events during two-finger scroll, got " + cb.wheelCount);
        check(cb.rightClickPresses == 0,
                "200ms two-finger scroll must NOT trigger right-click, got " + cb.rightClickPresses);
    }

    // 2. Panel: stationary two-finger tap <=320ms MUST still trigger right-click.
    private static void testPanelTwoFingerStationaryTapStillRightClicks() {
        PanelTouchController ctrl = new PanelTouchController();
        RecordingPanelCallbacks cb = new RecordingPanelCallbacks();
        ctrl.onTouch(PanelTouchController.ACT_DOWN, 1, 500, 500, 2000, 1000, 1000, 16, 6, false, cb);
        ctrl.onTouch(PanelTouchController.ACT_POINTER_DOWN, 2, 500, 500, 2020, 1000, 1000, 16, 6, false, cb);
        // Tiny sub-slop tremor (2px) should not count as scroll.
        ctrl.onTouch(PanelTouchController.ACT_MOVE, 2, 501, 502, 2080, 1000, 1000, 16, 6, false, cb);
        ctrl.onTouch(PanelTouchController.ACT_POINTER_UP, 2, 501, 502, 2120, 1000, 1000, 16, 6, false, cb);
        ctrl.onTouch(PanelTouchController.ACT_UP, 1, 501, 502, 2150, 1000, 1000, 16, 6, false, cb);
        check(cb.wheelCount == 0, "stationary two-finger tap must emit 0 wheel events");
        check(cb.rightClickPresses == 1, "stationary two-finger tap must trigger right-click");
    }

    // 3. A11y Wheel: 50ms double-scroll tail flush + direction reversal isolation + stale drop.
    private static void testWheelDoubleScrollTailAndReversal() {
        LiveInputEngine.WheelScrollController wheel = new LiveInputEngine.WheelScrollController();
        RecordingWheelSink sink = new RecordingWheelSink();
        // t=0: scroll down (-40) dispatches immediately.
        wheel.onWheelTick(0, 500, 1000, 0, -40, 1080, 2400, sink);
        check(sink.swipes.size() == 1, "first tick must dispatch immediately");
        check(sink.swipes.get(0)[3] < sink.swipes.get(0)[1], "first tick must swipe upward (negative dy)");

        // t=50: second scroll down (-40) inside 95ms cooldown -> schedules flush at +45ms.
        wheel.onWheelTick(50, 500, 1000, 0, -40, 1080, 2400, sink);
        check(sink.swipes.size() == 1, "second tick inside cooldown waits for tail flush");
        check(sink.scheduledGen > 0 && sink.scheduledDelay == 45L,
                "expected 45ms tail flush schedule, got delay=" + sink.scheduledDelay);

        // t=95: scheduled tail flush fires and delivers the second tick cleanly.
        wheel.onFlushTimerFired(95, sink.scheduledGen, sink);
        check(sink.swipes.size() == 2, "tail flush at t=95ms must deliver second tick");
        check(sink.swipes.get(1)[3] < sink.swipes.get(1)[1], "tail tick must keep downward scroll direction");

        // t=130: scroll down (-40) inside cooldown, then t=150 reverse UP (+30):
        // old pending (-40) MUST be cleared and NOT cancel or contaminate (+30)!
        wheel.onWheelTick(130, 500, 1000, 0, -40, 1080, 2400, sink);
        long oldGen = sink.scheduledGen;
        wheel.onWheelTick(150, 500, 1000, 0, 30, 1080, 2400, sink);
        long newGen = sink.scheduledGen;
        check(newGen != oldGen, "direction reversal must invalidate old flush timer");
        // Stale old timer firing must do nothing.
        wheel.onFlushTimerFired(190, oldGen, sink);
        check(sink.swipes.size() == 2, "stale flush timer must be ignored");
        // New timer firing at t=190 dispatches purely positive (+30) reverse scroll!
        wheel.onFlushTimerFired(190, newGen, sink);
        check(sink.swipes.size() == 3, "reversed tick must flush at t=190ms");
        check(sink.swipes.get(2)[3] > sink.swipes.get(2)[1],
                "reversed tick must swipe downward (positive dy), not contaminated by old -40");
    }

    // 4. A11y Pointer: rapid <35ms turnaround preserves turnaround waypoint; live hold fires while held.
    private static void testLivePointerRapidTurnaroundAndHold() {
        LiveInputEngine.LivePointerController ctrl = new LiveInputEngine.LivePointerController();
        RecordingPointerSink sink = new RecordingPointerSink();

        // 4a. Hold still >= 140ms triggers live stroke WHILE STILL HELD, then drag continues it.
        ctrl.onPointerDown(200, 300, sink);
        check(sink.scheduledHoldDelay == LiveInputEngine.HOLD_START_DELAY_MS, "hold timer scheduled");
        ctrl.onHoldTimerFired(sink.scheduledHoldGen, sink);
        check(sink.events.size() == 1 && sink.events.get(0).startsWith("start:"),
                "hold timer must start live stroke BEFORE mouse-up");
        // Move right to 400, then rapidly reverse back to 240 BEFORE the first 35ms segment completes!
        ctrl.onPointerMove(320, 300, sink);
        ctrl.onPointerMove(400, 300, sink);
        ctrl.onPointerMove(320, 300, sink);
        ctrl.onPointerMove(240, 300, sink);
        long g1 = ctrl.activeGeneration();
        ctrl.onStrokeCompleted(g1, sink);
        check(sink.segmentCoords.size() == 2, "continueStroke must fire on onCompleted");
        float[] seg2 = sink.segmentCoords.get(1);
        float maxX = 0f;
        for (int i = 0; i < seg2.length; i += 2) {
            maxX = Math.max(maxX, seg2[i]);
        }
        check(maxX >= 399f,
                "rapid <35ms turnaround peak x=400 MUST be preserved in continueStroke, got maxX=" + maxX);
        check(Math.abs(seg2[seg2.length - 2] - 240f) < 0.5f,
                "continueStroke must end at latest x=240");
        ctrl.onPointerUp(240, 300, sink);
        ctrl.onStrokeCompleted(g1, sink);
        check(!sink.segmentContinues.get(sink.segmentContinues.size() - 1),
                "final segment on pointerUp must have willContinue=false");
    }

    // 5. A11y Pointer: back-to-back rapid drags — stale onCancelled/onCompleted from drag #1 MUST NOT clobber drag #2!
    private static void testBackToBackDragStaleCallbacksCannotClobber() {
        LiveInputEngine.LivePointerController ctrl = new LiveInputEngine.LivePointerController();
        RecordingPointerSink sink = new RecordingPointerSink();

        // Drag #1 starts and is in flight when released.
        ctrl.onPointerDown(100, 100, sink);
        ctrl.onPointerMove(160, 100, sink);
        long gen1 = ctrl.activeGeneration();
        ctrl.onPointerUp(180, 100, sink);

        // Immediately start Drag #2 (10ms later) BEFORE Drag #1's async callbacks arrive!
        ctrl.onPointerDown(300, 400, sink);
        ctrl.onPointerMove(360, 400, sink);
        long gen2 = ctrl.activeGeneration();
        check(gen2 > gen1, "drag #2 must advance generation");
        check(ctrl.isStrokeActive(), "drag #2 stroke must be active");

        // Now Android delivers Drag #1's stale onCancelled(gen1) AND stale onCompleted(gen1)!
        ctrl.onStrokeCancelled(gen1);
        ctrl.onStrokeCompleted(gen1, sink);

        check(ctrl.isStrokeActive(),
                "stale onCancelled/onCompleted from drag #1 MUST NOT clear drag #2 state!");

        // Drag #2 continues and finishes cleanly!
        ctrl.onPointerMove(460, 420, sink);
        int segsBefore = sink.segmentCoords.size();
        ctrl.onStrokeCompleted(gen2, sink);
        check(sink.segmentCoords.size() == segsBefore + 1,
                "drag #2 must continue smoothly after stale drag #1 callbacks");
        ctrl.onPointerUp(460, 420, sink);
        ctrl.onStrokeCompleted(gen2, sink);
        check(!ctrl.isStrokeActive(), "drag #2 finishes cleanly on release");
    }

    // 6. Production regression (100/100 in direct & touchpad): single finger moves 70px at 50ms ->
    //    2nd finger lands at 70ms -> lift at 155/176ms MUST NOT emit right-click or orphan left release.
    private static void testPanelMove70pxThenSecondFingerNoRightClickOrOrphanRelease() {
        for (boolean touchpad : new boolean[] {false, true}) {
            PanelTouchController ctrl = new PanelTouchController();
            String mode = touchpad ? "touchpad" : "direct";
            for (int iter = 0; iter < 100; iter++) {
                RecordingPanelCallbacks cb = new RecordingPanelCallbacks();
                long base = 10_000L + iter * 500L;
                ctrl.onTouch(PanelTouchController.ACT_DOWN, 1, 300, 300, base, 1280, 760, 16, 6, touchpad, cb);
                ctrl.onTouch(PanelTouchController.ACT_MOVE, 1, 370, 300, base + 50, 1280, 760, 16, 6, touchpad, cb);
                ctrl.onTouch(PanelTouchController.ACT_POINTER_DOWN, 2, 370, 300, base + 70, 1280, 760, 16, 6, touchpad, cb);
                ctrl.onTouch(PanelTouchController.ACT_POINTER_UP, 2, 370, 300, base + 155, 1280, 760, 16, 6, touchpad, cb);
                ctrl.onTouch(PanelTouchController.ACT_UP, 1, 370, 300, base + 176, 1280, 760, 16, 6, touchpad, cb);
                cb.assertBalanced("move70px+2ndFinger[" + mode + "]#" + iter);
                check(cb.rightClickPresses == 0,
                        "move70px+2ndFinger[" + mode + "] must NOT emit right-click: " + cb.events);
                if (touchpad) {
                    check(cb.leftPresses == 0 && cb.leftReleases == 0,
                            "touchpad move70px+2ndFinger must emit 0 left-button events: " + cb.events);
                } else {
                    check(cb.leftPresses == 1 && cb.leftReleases == 1,
                            "direct drag+2ndFinger must emit exact 1 press + 1 release: " + cb.events);
                }
            }
        }
    }

    // 7. Production regression: two-finger scroll -> lift 2nd finger -> re-press 2nd finger -> lift
    //    within 320ms MUST NOT emit right-click in either mode.
    private static void testPanelTwoFingerScrollReLandSecondFingerNoRightClick() {
        for (boolean touchpad : new boolean[] {false, true}) {
            PanelTouchController ctrl = new PanelTouchController();
            String mode = touchpad ? "touchpad" : "direct";
            for (int iter = 0; iter < 100; iter++) {
                RecordingPanelCallbacks cb = new RecordingPanelCallbacks();
                long base = 80_000L + iter * 500L;
                ctrl.onTouch(PanelTouchController.ACT_DOWN, 1, 500, 500, base, 1280, 760, 16, 6, touchpad, cb);
                ctrl.onTouch(PanelTouchController.ACT_POINTER_DOWN, 2, 500, 500, base + 10, 1280, 760, 16, 6, touchpad, cb);
                ctrl.onTouch(PanelTouchController.ACT_MOVE, 2, 500, 560, base + 60, 1280, 760, 16, 6, touchpad, cb);
                ctrl.onTouch(PanelTouchController.ACT_POINTER_UP, 2, 500, 560, base + 90, 1280, 760, 16, 6, touchpad, cb);
                // Re-land 2nd finger within 320ms window!
                ctrl.onTouch(PanelTouchController.ACT_POINTER_DOWN, 2, 500, 560, base + 130, 1280, 760, 16, 6, touchpad, cb);
                ctrl.onTouch(PanelTouchController.ACT_POINTER_UP, 2, 500, 560, base + 170, 1280, 760, 16, 6, touchpad, cb);
                ctrl.onTouch(PanelTouchController.ACT_UP, 1, 500, 560, base + 200, 1280, 760, 16, 6, touchpad, cb);
                cb.assertBalanced("scrollReLand[" + mode + "]#" + iter);
                check(cb.wheelCount >= 1, "expected scroll wheel events before re-land");
                check(cb.rightClickPresses == 0,
                        "re-landing 2nd finger after scroll[" + mode + "] must NOT emit right-click: " + cb.events);
            }
        }
    }

    // 8. Production regression: drag cancelled (ACT_CANCEL or focus loss) -> subsequent lift
    //    MUST NOT emit compensating click or unbalanced button release.
    private static void testPanelCancelledDragNoCompensatingClick() {
        for (boolean touchpad : new boolean[] {false, true}) {
            PanelTouchController ctrl = new PanelTouchController();
            RecordingPanelCallbacks cb = new RecordingPanelCallbacks();
            String mode = touchpad ? "touchpad" : "direct";
            ctrl.onTouch(PanelTouchController.ACT_DOWN, 1, 200, 200, 1000, 1280, 760, 16, 6, touchpad, cb);
            ctrl.onTouch(PanelTouchController.ACT_MOVE, 1, 280, 200, 1050, 1280, 760, 16, 6, touchpad, cb);
            ctrl.onTouch(PanelTouchController.ACT_CANCEL, 1, 280, 200, 1080, 1280, 760, 16, 6, touchpad, cb);
            // Simulate stray late ACT_UP after cancellation.
            int eventsAfterCancel = cb.events.size();
            ctrl.onTouch(PanelTouchController.ACT_UP, 1, 280, 200, 1110, 1280, 760, 16, 6, touchpad, cb);
            cb.assertBalanced("cancelDrag[" + mode + "]");
            check(cb.events.size() == eventsAfterCancel,
                    "late ACT_UP after ACT_CANCEL[" + mode + "] must not emit compensating click: " + cb.events);
            check(cb.rightClickPresses == 0, "cancelled drag must not right-click");

            // Also verify stationary 2-finger tap works in BOTH direct and touchpad modes right after!
            RecordingPanelCallbacks cb2 = new RecordingPanelCallbacks();
            ctrl.onTouch(PanelTouchController.ACT_DOWN, 1, 400, 400, 2000, 1280, 760, 16, 6, touchpad, cb2);
            ctrl.onTouch(PanelTouchController.ACT_POINTER_DOWN, 2, 400, 400, 2020, 1280, 760, 16, 6, touchpad, cb2);
            ctrl.onTouch(PanelTouchController.ACT_POINTER_UP, 2, 400, 400, 2110, 1280, 760, 16, 6, touchpad, cb2);
            ctrl.onTouch(PanelTouchController.ACT_UP, 1, 400, 400, 2150, 1280, 760, 16, 6, touchpad, cb2);
            cb2.assertBalanced("normalTwoFingerTap[" + mode + "]");
            check(cb2.rightClickPresses == 1,
                    "stationary two-finger tap[" + mode + "] must still trigger right-click");
        }
    }

    // 9. Quest 3 AccessibilitySupport: reject VrShell relay dead-ends, classify all 5 states,
    //    prioritize App Details when ACCESS_RESTRICTED_SETTINGS=deny.
    private static void testQuestAccessibilityStatusAndLaunchPlan() {
        String pkg = "dev.rustflows";
        String svc = "dev.rustflows.RustFlowsAccessibilityService";

        // VrShell relay MUST be blocked and NEVER treated as a usable settings entry.
        check(AccessibilitySupport.isBlockedRelayComponent(
                        AccessibilitySupport.VRSHELL_PACKAGE,
                        AccessibilitySupport.VRSHELL_RELAY_CLASS),
                "VrShell relay must be blocked");
        List<AccessibilitySupport.LaunchCandidate> onlyRelay =
                Arrays.asList(
                        new AccessibilitySupport.LaunchCandidate(
                                AccessibilitySupport.TARGET_IMPLICIT_A11Y,
                                AccessibilitySupport.VRSHELL_PACKAGE,
                                AccessibilitySupport.VRSHELL_RELAY_CLASS,
                                true));
        check(AccessibilitySupport.planLaunchOrder(AccessibilitySupport.STATUS_NOT_ENABLED, onlyRelay).isEmpty(),
                "VrShell-only resolution must yield empty launch plan (OPEN_UNAVAILABLE)");

        // Quest 3 real-device baseline state: ACCESS_RESTRICTED_SETTINGS=deny + com.android.settings present.
        int restrictedStatus =
                AccessibilitySupport.classifyStatus(false, false, null, pkg, svc, true, true, true);
        check(restrictedStatus == AccessibilitySupport.STATUS_RESTRICTED,
                "restricted settings denied must classify as STATUS_RESTRICTED");
        List<AccessibilitySupport.LaunchCandidate> questCandidates =
                Arrays.asList(
                        new AccessibilitySupport.LaunchCandidate(
                                AccessibilitySupport.TARGET_SERVICE_DETAILS,
                                AccessibilitySupport.SETTINGS_PACKAGE,
                                AccessibilitySupport.CLS_A11Y_DETAILS,
                                true),
                        new AccessibilitySupport.LaunchCandidate(
                                AccessibilitySupport.TARGET_A11Y_LIST,
                                AccessibilitySupport.SETTINGS_PACKAGE,
                                AccessibilitySupport.CLS_A11Y_LIST,
                                true),
                        new AccessibilitySupport.LaunchCandidate(
                                AccessibilitySupport.TARGET_APP_DETAILS,
                                AccessibilitySupport.SETTINGS_PACKAGE,
                                AccessibilitySupport.CLS_APP_DETAILS,
                                true),
                        new AccessibilitySupport.LaunchCandidate(
                                AccessibilitySupport.TARGET_IMPLICIT_A11Y,
                                AccessibilitySupport.VRSHELL_PACKAGE,
                                AccessibilitySupport.VRSHELL_RELAY_CLASS,
                                true));
        List<AccessibilitySupport.LaunchCandidate> restrictedPlan =
                AccessibilitySupport.planLaunchOrder(restrictedStatus, questCandidates);
        check(restrictedPlan.size() == 3, "VrShell relay must be stripped from plan");
        check(restrictedPlan.get(0).targetKind == AccessibilitySupport.TARGET_APP_DETAILS,
                "when restricted, App Details must be launched first");
        check(AccessibilitySupport.outcomeForTarget(restrictedStatus, restrictedPlan.get(0).targetKind)
                        == AccessibilitySupport.OPEN_APP_DETAILS_FOR_RESTRICTED,
                "outcome must identify restricted App Details guidance");

        // After user allows restricted settings -> prioritize AccessibilityDetailsSettingsActivity.
        int normalStatus =
                AccessibilitySupport.classifyStatus(false, false, null, pkg, svc, false, true, true);
        check(normalStatus == AccessibilitySupport.STATUS_NOT_ENABLED, "expected STATUS_NOT_ENABLED");
        List<AccessibilitySupport.LaunchCandidate> normalPlan =
                AccessibilitySupport.planLaunchOrder(normalStatus, questCandidates);
        check(normalPlan.get(0).targetKind == AccessibilitySupport.TARGET_SERVICE_DETAILS,
                "normal state must prioritize explicit AccessibilityDetailsSettingsActivity");
        check(normalPlan.get(1).targetKind == AccessibilitySupport.TARGET_A11Y_LIST,
                "second fallback must be AccessibilitySettingsActivity");
        check(normalPlan.get(2).targetKind == AccessibilitySupport.TARGET_APP_DETAILS,
                "third fallback must be InstalledAppDetails");

        // Enabled in Settings.Secure (shorthand or full) but service not bound -> ENABLED_UNBOUND.
        check(AccessibilitySupport.classifyStatus(
                        false, true, "dev.rustflows/.RustFlowsAccessibilityService", pkg, svc, false, true, true)
                == AccessibilitySupport.STATUS_ENABLED_UNBOUND,
                "enabled setting without bound service must be STATUS_ENABLED_UNBOUND");
        // Connected takes highest priority.
        check(AccessibilitySupport.classifyStatus(true, true, null, pkg, svc, true, false, false)
                == AccessibilitySupport.STATUS_CONNECTED,
                "bound service must always be STATUS_CONNECTED");
        // No usable entry -> STATUS_UNAVAILABLE.
        check(AccessibilitySupport.classifyStatus(false, false, null, pkg, svc, false, false, false)
                == AccessibilitySupport.STATUS_UNAVAILABLE,
                "missing usable entry must be STATUS_UNAVAILABLE");
    }

    // 10. PanelFrameConverter: bit-exact BGRA->ARGB full & sparse partial-rect + 1080p micro-bench.
    private static void testPanelFrameConverterExactAndFast() {
        int w = 1920;
        int h = 1080;
        int pixels = w * h;
        ByteBuffer direct = ByteBuffer.allocateDirect(pixels * 4);
        for (int i = 0; i < pixels; i++) {
            direct.put((byte) (i & 0xFF)); // B
            direct.put((byte) ((i >> 3) & 0xFF)); // G
            direct.put((byte) ((i >> 6) & 0xFF)); // R
            direct.put((byte) 0x00); // A=0 must become opaque 0xFF
        }
        direct.flip();
        int[] argb = new int[pixels];
        check(PanelFrameConverter.bgraBufferToArgb(w, h, direct, argb), "full direct convert failed");
        for (int sample : new int[] {0, 1, 1919, pixels / 2, pixels - 1}) {
            int b = sample & 0xFF;
            int g = (sample >> 3) & 0xFF;
            int r = (sample >> 6) & 0xFF;
            int expected = 0xFF000000 | (r << 16) | (g << 8) | b;
            check(argb[sample] == expected,
                    "pixel mismatch at " + sample + ": got " + Integer.toHexString(argb[sample]));
        }

        // Mutate two opposite 64x64 corners in BGRA and convert ONLY those two sparse rects.
        int[] sparseArg = argb.clone();
        direct.put(0, (byte) 0x11);
        direct.put(1, (byte) 0x22);
        direct.put(2, (byte) 0x33);
        int brOff = ((h - 1) * w + (w - 1)) * 4;
        direct.put(brOff, (byte) 0x44);
        direct.put(brOff + 1, (byte) 0x55);
        direct.put(brOff + 2, (byte) 0x66);
        check(PanelFrameConverter.bgraBufferRectToArgb(w, h, direct, 0, 0, 64, 64, sparseArg),
                "top-left rect convert failed");
        check(PanelFrameConverter.bgraBufferRectToArgb(w, h, direct, w - 64, h - 56, 64, 56, sparseArg),
                "bottom-right rect convert failed");
        check(sparseArg[0] == 0xFF332211, "top-left sparse pixel mismatch");
        check(sparseArg[pixels - 1] == 0xFF665544, "bottom-right sparse pixel mismatch");
        check(sparseArg[pixels / 2] == argb[pixels / 2], "untouched center pixel must stay identical");

        // Local JVM micro-benchmark (10 rounds @ 1080p): old byte loop vs IntBuffer vs sparse 2-corner.
        int[] benchDst = new int[pixels];
        byte[] rowScratch = new byte[w * 4];
        long t0 = System.nanoTime();
        for (int r = 0; r < 10; r++) {
            direct.rewind();
            for (int y = 0, dst = 0; y < h; y++) {
                direct.get(rowScratch, 0, w * 4);
                for (int p = 0; p < w * 4; p += 4, dst++) {
                    int b = rowScratch[p] & 0xFF;
                    int g = rowScratch[p + 1] & 0xFF;
                    int red = rowScratch[p + 2] & 0xFF;
                    benchDst[dst] = 0xFF000000 | (red << 16) | (g << 8) | b;
                }
            }
        }
        double oldFullMs = (System.nanoTime() - t0) / 1e6 / 10.0;

        long t1 = System.nanoTime();
        for (int r = 0; r < 10; r++) {
            PanelFrameConverter.bgraBufferToArgb(w, h, direct, benchDst);
        }
        double newFullMs = (System.nanoTime() - t1) / 1e6 / 10.0;

        long t2 = System.nanoTime();
        for (int r = 0; r < 100; r++) {
            PanelFrameConverter.bgraBufferRectToArgb(w, h, direct, 0, 0, 64, 64, benchDst);
            PanelFrameConverter.bgraBufferRectToArgb(w, h, direct, w - 64, h - 56, 64, 56, benchDst);
        }
        double sparseMs = (System.nanoTime() - t2) / 1e6 / 100.0;

        System.out.printf(
                "PanelFrameConverter 1080p JVM bench: old_byte_loop=%.3fms/frame, new_intbuf_full=%.3fms/frame, sparse_2corners=%.3fms/frame%n",
                oldFullMs, newFullMs, sparseMs);
    }

    private static void testPanelGestureBoundaries() {
        for (boolean trackpad : new boolean[] {false, true}) {
            PanelTouchController ctrl = new PanelTouchController();
            for (String action : new String[] {"drag", "relift", "third", "move", "lift",
                    "firstLift", "finalLift", "cancel", "focus", "tap"}) {
                RecordingPanelCallbacks cb = new RecordingPanelCallbacks();
                ctrl.onTouch(PanelTouchController.ACT_DOWN, 1, 10, 10, 1, 800, 600, 16, 6, trackpad, cb);
                boolean drag = action.equals("drag") || action.equals("cancel") || action.equals("focus");
                if (drag) {
                    ctrl.onTouch(PanelTouchController.ACT_MOVE, 1, 100, 10, 20, 800, 600, 16, 6, trackpad, cb);
                }
                if (action.equals("focus")) {
                    ctrl.cancelActiveGesture(cb);
                } else if (action.equals("cancel")) {
                    ctrl.onTouch(PanelTouchController.ACT_CANCEL, 1, 100, 10, 30, 800, 600, 16, 6, trackpad, cb);
                } else {
                    // Return to the origin after dragging to check full gesture history.
                    ctrl.onTouch(PanelTouchController.ACT_POINTER_DOWN, 2, 10, 10, 60, 20,
                            40, 800, 600, 16, 6, trackpad, cb);
                    if (action.equals("third")) {
                        ctrl.onTouch(PanelTouchController.ACT_POINTER_DOWN, 3, 10, 10, 60, 20,
                                50, 800, 600, 16, 6, trackpad, cb);
                    }
                    if (action.equals("move")) {
                        ctrl.onTouch(PanelTouchController.ACT_MOVE, 2, 10, 10, 140, 20,
                                60, 800, 600, 16, 6, trackpad, cb);
                    }
                    ctrl.onTouch(PanelTouchController.ACT_POINTER_UP, 2,
                            action.equals("firstLift") ? 80 : 10, 10, action.equals("lift") ? 140 : 60, 20,
                            80, 800, 600, 16, 6, trackpad, cb);
                    if (action.equals("relift")) {
                        ctrl.onTouch(PanelTouchController.ACT_POINTER_DOWN, 2, 10, 10, 60, 20,
                                90, 800, 600, 16, 6, trackpad, cb);
                        ctrl.onTouch(PanelTouchController.ACT_POINTER_UP, 2, 10, 10, 60, 20,
                                100, 800, 600, 16, 6, trackpad, cb);
                    }
                }
                ctrl.onTouch(PanelTouchController.ACT_UP, 1, action.equals("finalLift") ? 120 : 10, 10,
                        120, 800, 600, 16, 6, trackpad, cb);
                List<String> buttons = new ArrayList<>();
                for (String event : cb.events) {
                    if (event.startsWith("btn:")) buttons.add(event);
                }
                List<String> expected = action.equals("tap") ? List.of("btn:2:true", "btn:2:false")
                        : drag && !trackpad ? List.of("btn:1:true", "btn:1:false") : List.of();
                check(buttons.equals(expected), action + " trackpad=" + trackpad + " " + buttons);
            }
        }
    }

    private static void testPanelPhysicalInputs() {
        List<String> events = new ArrayList<>();
        PanelTouchController.HeldInputs.Sink sink = new PanelTouchController.HeldInputs.Sink() {
            public void key(int usage, boolean pressed) {
                events.add("K" + usage + (pressed ? "+" : "-"));
            }
            public void button(int number, boolean pressed) {
                events.add("B" + number + (pressed ? "+" : "-"));
            }
        };
        var panel = new PanelTouchController.HeldInputs(sink);
        var other = new PanelTouchController.HeldInputs(sink);
        panel.key(224, true, false);
        other.key(225, true, false);
        panel.mouse(3, true);
        panel.cancelMouse();
        panel.mouse(3, false); // stale MOVE still reports both buttons after CANCEL
        panel.mouse(1, true);
        panel.releaseAll();
        panel.releaseAll();
        panel.key(224, true, true); // stale keyboard repeat
        panel.key(224, false, false);
        other.key(225, false, false);
        check(events.equals(List.of("K224+", "K225+", "B1+", "B2+", "B1-", "B2-",
                "B1+", "B1-", "K224-", "K225-")), "physical input ownership " + events);
    }

    private static void testAbortedStrokeNeverBecomesTap() {
        for (String abort : new String[] {"move", "hold", "continue", "cancel"}) {
            var ctrl = new LiveInputEngine.LivePointerController();
            var sink = new RecordingPointerSink();
            ctrl.onPointerDown(10, 10, sink);
            long gen = ctrl.activeGeneration();
            sink.acceptStart = !(abort.equals("move") || abort.equals("hold"));
            if (abort.equals("hold")) {
                ctrl.onHoldTimerFired(gen, sink);
            } else {
                ctrl.onPointerMove(100, 10, sink);
                if (abort.equals("continue")) {
                    sink.acceptContinue = false;
                    ctrl.onStrokeCompleted(gen, sink);
                } else if (abort.equals("cancel")) {
                    ctrl.onStrokeCancelled(gen);
                }
            }
            int before = sink.events.size();
            ctrl.onHoldTimerFired(gen, sink);
            ctrl.onPointerMove(200, 10, sink);
            ctrl.onPointerUp(200, 10, sink);
            check(before > 0 && sink.events.size() == before, abort + " " + sink.events);
            ctrl.onPointerDown(30, 30, sink);
            ctrl.onStrokeCancelled(gen);
            ctrl.onPointerUp(30, 30, sink);
            check(sink.events.size() == before + 1 && sink.events.get(before).startsWith("tap:"),
                    abort + " must not block the next tap");
        }
    }

    public static void main(String[] args) {
        testPanelTwoFingerScrollNoRightClick();
        testPanelTwoFingerStationaryTapStillRightClicks();
        testWheelDoubleScrollTailAndReversal();
        testLivePointerRapidTurnaroundAndHold();
        testBackToBackDragStaleCallbacksCannotClobber();
        testPanelMove70pxThenSecondFingerNoRightClickOrOrphanRelease();
        testPanelTwoFingerScrollReLandSecondFingerNoRightClick();
        testPanelCancelledDragNoCompensatingClick();
        testQuestAccessibilityStatusAndLaunchPlan();
        testPanelFrameConverterExactAndFast();
        testPanelGestureBoundaries();
        testPanelPhysicalInputs();
        testAbortedStrokeNeverBecomesTap();
        System.out.println("InputEngineTest: ALL 13 JAVA PRODUCTION TESTS PASSED");
    }
}
