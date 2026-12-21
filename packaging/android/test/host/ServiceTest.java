package dev.rustflows;

import android.os.Handler;
import android.os.SystemClock;
import android.view.accessibility.AccessibilityNodeInfo;

import static dev.rustflows.RustFlowsAccessibilityService.*;

public class ServiceTest {
    static int failed;
    static int checks;

    static void check(boolean ok, String message) {
        checks++;
        if (!ok) {
            failed++;
            System.err.println(message);
        }
    }

    static void edit(AccessibilityNodeInfo editor, String text, int a, int b, Runnable action,
                     String expected, int caret) {
        editor.text = text;
        editor.a = a;
        editor.b = b;
        action.run();
        check(editor.text.equals(expected) && editor.a == caret && editor.b == caret,
                "expected " + expected + " at " + caret + " got " + editor.text + " at " + editor.a);
    }

    static void testEdit() {
        RustFlowsAccessibilityService service = new RustFlowsAccessibilityService();
        service.onServiceConnected();
        AccessibilityNodeInfo editor = service.editor;
        edit(editor, "abcd", 2, 2, () -> injectText("X"), "abXcd", 3);
        edit(editor, "abcd", 3, 1, () -> injectText("😀"), "a😀d", 3);
        edit(editor, "abcd", 2, 2, () -> injectBackspace(), "acd", 1);
        edit(editor, "abcd", 3, 1, () -> injectBackspace(), "ad", 1);
        edit(editor, "abcd", 0, 0, () -> injectBackspace(), "abcd", 0);
        edit(editor, "a😀b", 3, 3, () -> injectBackspace(), "ab", 1);
        edit(editor, "a😀b", 2, 2, () -> injectText("X"), "a😀Xb", 4);
        edit(editor, "a😀b", 1, 2, () -> injectEditAction(2), "ab", 1);
        edit(editor, "abcd", 2, 2, () -> injectEnter(), "ab\ncd", 3);
        edit(editor, "abcd", 1, 3, () -> injectEditAction(12), "a    d", 5);
        edit(editor, "abcd", -1, -1, () -> injectText("X"), "abcdX", 5);
        edit(editor, "abcd", -1, -1, () -> injectBackspace(), "abc", 3);
        service.onDestroy();
    }

    static void reconnect(int mode) {
        Handler.queue.clear();
        RustFlowsAccessibilityService old = new RustFlowsAccessibilityService();
        old.onServiceConnected();
        SystemClock.now += 500;
        onPointerDown(50, 50);
        injectWheelTick(50, 50, 0, 1, 1080, 1920);
        injectWheelTick(50, 50, 0, 1, 1080, 1920);
        Runnable[] delayed = Handler.queue.toArray(new Runnable[0]);
        check(delayed.length == 2, "expected hold and wheel timers");
        if (mode == 0) old.onUnbind(null);
        if (mode == 1) old.onDestroy();
        RustFlowsAccessibilityService fresh = new RustFlowsAccessibilityService();
        fresh.onServiceConnected();
        check(Handler.queue.isEmpty(), "old timers survived service replacement");
        SystemClock.now += 150;
        for (Runnable callback : delayed) callback.run();
        onPointerUp(50, 50);
        check(fresh.count == 0, "stale gesture reached new service");
        fresh.onDestroy();

        old = new RustFlowsAccessibilityService();
        old.onServiceConnected();
        onPointerDown(50, 50);
        onPointerMove(100, 100);
        var late = old.last;
        if (mode == 0) old.onUnbind(null);
        if (mode == 1) old.onDestroy();
        fresh = new RustFlowsAccessibilityService();
        fresh.onServiceConnected();
        late.onCompleted(null);
        check(fresh.count == 0, "stale continuation");
        onPointerDown(40, 40);
        old.onDestroy();
        late.onCancelled(null);
        onPointerUp(40, 40);
        check(fresh.count == 1 && isServiceEnabled(), "old destroy or cancel broke new tap");
        fresh.onDestroy();
    }

    public static void main(String[] args) {
        testEdit();
        for (int i = 0; i < 3; ++i) reconnect(i);
        System.out.println((checks - failed) + "/" + checks + " accessibility checks passed");
        if (failed > 0) throw new AssertionError(failed);
    }
}
