package dev.rustflows;

import android.app.AppOpsManager;
import android.app.NativeActivity;
import android.content.ClipData;
import android.content.ClipboardManager;
import android.content.ComponentName;
import android.content.Context;
import android.content.Intent;
import android.content.pm.ActivityInfo;
import android.content.pm.PackageManager;
import android.content.pm.ResolveInfo;
import android.content.res.Configuration;
import android.database.Cursor;
import android.graphics.Bitmap;
import android.graphics.BitmapFactory;
import android.graphics.Rect;
import android.media.AudioManager;
import android.media.projection.MediaProjectionConfig;
import android.media.projection.MediaProjectionManager;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.os.PowerManager;
import android.os.Process;
import android.provider.OpenableColumns;
import android.provider.Settings;
import android.text.InputType;
import android.util.DisplayMetrics;
import android.util.Log;
import android.view.Display;
import android.view.InputDevice;
import android.view.KeyEvent;
import android.view.MotionEvent;
import android.view.View;
import android.view.ViewGroup;
import android.view.WindowInsets;
import android.view.WindowInsetsController;
import android.view.WindowManager;
import android.view.inputmethod.BaseInputConnection;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputConnection;
import android.view.inputmethod.InputMethodManager;
import android.widget.FrameLayout;

import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.lang.ref.WeakReference;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.atomic.AtomicInteger;

/**
 * {@link NativeActivity} subclass for Android phones, tablets, and Meta Quest / Horizon OS headsets.
 *
 * <p>Provides:
 * <ul>
 *   <li>A hidden {@link ImeBridgeView} implementing {@link View#onCheckIsTextEditor()} and
 *       {@link InputConnection} so Android 12-15 and Meta Quest 3's {@code KeyboardInputMethodService}
 *       reliably open and deliver English, symbol, Chinese Pinyin, and editing keys into Rust;</li>
 *   <li>Window focus &amp; {@link ClipboardManager.OnPrimaryClipChangedListener} tracking so Rust
 *       never polls {@code getPrimaryClip()} while unfocused (preventing Android 10+ denials and
 *       Android 12+ paste-toast spam);</li>
 *   <li>Screen capture consent, display dimensions, Accessibility Settings shortcut, and in-app
 *       APK installer launch via JNI.</li>
 * </ul>
 */
public class RustFlowsActivity extends NativeActivity {
    static {
        System.loadLibrary("rustflows");
    }

    private static final int REQ_MEDIA_PROJECTION = 0x5246;
    private static final int REQ_PICK_FILES = 0x5247;
    private static final int SHORTCUT_PREV_SCREEN = 1;
    private static final int SHORTCUT_NEXT_SCREEN = 2;
    private static final int SHORTCUT_TOGGLE_KEYBOARD = 3;
    private static final int SHORTCUT_TOGGLE_PROPS = 4;
    private static final int SHORTCUT_TOGGLE_LAYOUT = 5;
    private static final int SHORTCUT_RIGHT_CLICK = 6;

    // Key codes shared with rf-sys-android/src/host.rs (nativeOnImeKey).
    private static final int IME_KEY_BACKSPACE = 1;
    private static final int IME_KEY_ENTER = 2;
    private static final int IME_KEY_TAB = 3;
    private static final int IME_KEY_ESCAPE = 4;
    private static final int IME_KEY_DELETE = 5;
    private static final int IME_KEY_LEFT = 6;
    private static final int IME_KEY_RIGHT = 7;
    private static final int IME_KEY_UP = 8;
    private static final int IME_KEY_DOWN = 9;

    private static volatile WeakReference<RustFlowsActivity> current = new WeakReference<>(null);
    private static volatile int cachedWidth = 0;
    private static volatile int cachedHeight = 0;
    private static volatile int cachedRefreshHz = 0;
    private static volatile boolean windowFocused = false;
    private static volatile boolean imeRequested = false;
    private static volatile boolean privacyScreenActive = false;
    private static final AtomicInteger clipboardGen = new AtomicInteger(1);

    private ImeBridgeView imeBridge;
    private ClipboardManager clipboardManager;
    private final ClipboardManager.OnPrimaryClipChangedListener clipListener =
            clipboardGen::incrementAndGet;

    private static native void nativeOnImeCommit(byte[] utf8);

    private static native void nativeOnImeKey(int keyCode, int count);

    private static native void nativeOnScroll(int dx, int dy);

    private static native void nativeOnMouseButton(int button, boolean pressed);

    private static native void nativeOnThumbstick(float x, float y, boolean rightStick);

    private static native void nativeOnShortcut(int code);

    private static native void nativeOnFilesPicked(String[] paths);

    private static native void nativeRequestDestroy();

    private static native void nativeOnResumeRecheck();

    private int lastMouseButtons = 0;
    private boolean destroying = false;

    static RustFlowsActivity currentActivity() {
        return current.get();
    }

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        current = new WeakReference<>(this);
        refreshDisplayMetrics();
        attachImeBridge();
        registerClipboardListener();
    }

    @Override
    protected void onResume() {
        super.onResume();
        current = new WeakReference<>(this);
        refreshDisplayMetrics();
        attachImeBridge();
        windowFocused = hasWindowFocus();
        notifyAccessibilityStateChanged();
    }

    @Override
    protected void onPause() {
        windowFocused = false;
        releaseStaleMouseButtons();
        super.onPause();
    }

    @Override
    public void onWindowFocusChanged(boolean hasFocus) {
        super.onWindowFocusChanged(hasFocus);
        windowFocused = hasFocus;
        if (hasFocus) {
            // Re-sync clipboard and re-check accessibility/capture permissions upon returning
            // from system settings or browser.
            clipboardGen.incrementAndGet();
            notifyAccessibilityStateChanged();
            if (imeRequested) {
                applySoftKeyboard(true);
            }
        } else {
            releaseStaleMouseButtons();
        }
    }

    @Override
    public void onConfigurationChanged(Configuration newConfig) {
        super.onConfigurationChanged(newConfig);
        refreshDisplayMetrics();
    }

    @Override
    public void finish() {
        // During Activity relaunch/recreation, android-activity calls ANativeActivity_finish() on
        // the old Activity while onDestroy() is unwinding; guard against finishing a shared token.
        if (destroying) {
            return;
        }
        super.finish();
    }

    @Override
    protected void onDestroy() {
        destroying = true;
        windowFocused = false;
        imeRequested = false;
        releaseStaleMouseButtons();
        unregisterClipboardListener();
        if (imeBridge != null) {
            if (imeBridge.getParent() instanceof ViewGroup) {
                ((ViewGroup) imeBridge.getParent()).removeView(imeBridge);
            }
            imeBridge = null;
        }
        RustFlowsPanelActivity.closeAllPanels();
        if (current.get() == this) {
            current = new WeakReference<>(null);
        }
        // Wake android_main's winit EventLoop BEFORE super.onDestroy() calls
        // NativeActivity.unloadNativeCode() -> android-activity notify_destroyed(), which blocks
        // the Java main thread waiting for android_main to return (preventing 5000ms ANR).
        try {
            nativeRequestDestroy();
        } catch (UnsatisfiedLinkError ignored) {
            // Native library not yet loaded.
        }
        super.onDestroy();
    }

    static void notifyAccessibilityStateChanged() {
        try {
            nativeOnResumeRecheck();
        } catch (UnsatisfiedLinkError ignored) {
            // Native library not yet bound.
        }
    }

    private void releaseStaleMouseButtons() {
        int prev = lastMouseButtons;
        if (prev == 0) {
            return;
        }
        lastMouseButtons = 0;
        emitMouseButtonDelta(prev, 0, MotionEvent.BUTTON_SECONDARY, 2);
        emitMouseButtonDelta(prev, 0, MotionEvent.BUTTON_TERTIARY, 3);
        emitMouseButtonDelta(prev, 0, MotionEvent.BUTTON_BACK, 4);
        emitMouseButtonDelta(prev, 0, MotionEvent.BUTTON_FORWARD, 5);
    }

    @Override
    public boolean onGenericMotionEvent(MotionEvent event) {
        if (event != null) {
            int action = event.getActionMasked();
            if (action == MotionEvent.ACTION_SCROLL) {
                float v = event.getAxisValue(MotionEvent.AXIS_VSCROLL);
                float h = event.getAxisValue(MotionEvent.AXIS_HSCROLL);
                int dy = Math.round(v * 64f);
                int dx = Math.round(-h * 64f);
                if (dx != 0 || dy != 0) {
                    try {
                        nativeOnScroll(dx, dy);
                    } catch (UnsatisfiedLinkError ignored) {
                        // Native library not yet bound.
                    }
                    return true;
                }
            } else if ((event.getSource() & InputDevice.SOURCE_MOUSE) == InputDevice.SOURCE_MOUSE
                    && (action == MotionEvent.ACTION_BUTTON_PRESS
                            || action == MotionEvent.ACTION_BUTTON_RELEASE)) {
                int buttons = event.getButtonState();
                int changed = buttons ^ lastMouseButtons;
                if (changed != 0) {
                    lastMouseButtons = buttons;
                    emitMouseButtonDelta(changed, buttons, MotionEvent.BUTTON_SECONDARY, 2);
                    emitMouseButtonDelta(changed, buttons, MotionEvent.BUTTON_TERTIARY, 3);
                    emitMouseButtonDelta(changed, buttons, MotionEvent.BUTTON_BACK, 4);
                    emitMouseButtonDelta(changed, buttons, MotionEvent.BUTTON_FORWARD, 5);
                    if ((changed & (MotionEvent.BUTTON_SECONDARY | MotionEvent.BUTTON_TERTIARY)) != 0
                            && (buttons & MotionEvent.BUTTON_PRIMARY) == 0) {
                        return true;
                    }
                }
            } else if ((event.getSource() & InputDevice.SOURCE_JOYSTICK) == InputDevice.SOURCE_JOYSTICK
                    && action == MotionEvent.ACTION_MOVE) {
                float lx = deadzoneAxis(event.getAxisValue(MotionEvent.AXIS_X));
                float ly = deadzoneAxis(event.getAxisValue(MotionEvent.AXIS_Y));
                float rx = deadzoneAxis(event.getAxisValue(MotionEvent.AXIS_Z));
                float ry = deadzoneAxis(event.getAxisValue(MotionEvent.AXIS_RZ));
                try {
                    if (lx != 0f || ly != 0f) {
                        nativeOnThumbstick(lx, ly, false);
                    }
                    if (rx != 0f || ry != 0f) {
                        nativeOnThumbstick(rx, ry, true);
                    }
                } catch (UnsatisfiedLinkError ignored) {
                    // Native library not yet bound.
                }
            }
        }
        return super.onGenericMotionEvent(event);
    }

    @Override
    public boolean dispatchTouchEvent(MotionEvent event) {
        if (event != null && (event.getSource() & InputDevice.SOURCE_MOUSE) == InputDevice.SOURCE_MOUSE) {
            int buttons = event.getButtonState();
            int changed = buttons ^ lastMouseButtons;
            if (changed != 0) {
                lastMouseButtons = buttons;
                emitMouseButtonDelta(changed, buttons, MotionEvent.BUTTON_SECONDARY, 2);
                emitMouseButtonDelta(changed, buttons, MotionEvent.BUTTON_TERTIARY, 3);
                emitMouseButtonDelta(changed, buttons, MotionEvent.BUTTON_BACK, 4);
                emitMouseButtonDelta(changed, buttons, MotionEvent.BUTTON_FORWARD, 5);
                if ((changed & (MotionEvent.BUTTON_SECONDARY | MotionEvent.BUTTON_TERTIARY)) != 0
                        && (buttons & MotionEvent.BUTTON_PRIMARY) == 0) {
                    return true;
                }
            }
        }
        return super.dispatchTouchEvent(event);
    }

    @Override
    public boolean dispatchKeyEvent(KeyEvent event) {
        if (event != null && event.getAction() == KeyEvent.ACTION_DOWN && event.getRepeatCount() == 0) {
            int sc = 0;
            switch (event.getKeyCode()) {
                case KeyEvent.KEYCODE_BUTTON_L1:
                    sc = SHORTCUT_PREV_SCREEN;
                    break;
                case KeyEvent.KEYCODE_BUTTON_R1:
                    sc = SHORTCUT_NEXT_SCREEN;
                    break;
                case KeyEvent.KEYCODE_BUTTON_X:
                    sc = SHORTCUT_TOGGLE_KEYBOARD;
                    break;
                case KeyEvent.KEYCODE_BUTTON_Y:
                    sc = SHORTCUT_TOGGLE_PROPS;
                    break;
                case KeyEvent.KEYCODE_BUTTON_SELECT:
                    sc = SHORTCUT_TOGGLE_LAYOUT;
                    break;
                case KeyEvent.KEYCODE_BUTTON_B:
                    if ((event.getSource() & InputDevice.SOURCE_GAMEPAD) != 0) {
                        sc = SHORTCUT_RIGHT_CLICK;
                    }
                    break;
                default:
                    break;
            }
            if (sc != 0) {
                try {
                    nativeOnShortcut(sc);
                } catch (UnsatisfiedLinkError ignored) {
                    // Native library not yet bound.
                }
                return true;
            }
        }
        return super.dispatchKeyEvent(event);
    }

    private static float deadzoneAxis(float v) {
        return Math.abs(v) < 0.16f ? 0f : v;
    }

    private static void emitMouseButtonDelta(int changed, int currentBits, int mask, int btnId) {
        if ((changed & mask) == 0) {
            return;
        }
        try {
            nativeOnMouseButton(btnId, (currentBits & mask) != 0);
        } catch (UnsatisfiedLinkError ignored) {
            // Native library not yet bound.
        }
    }

    private void registerClipboardListener() {
        try {
            ClipboardManager cm = (ClipboardManager) getSystemService(Context.CLIPBOARD_SERVICE);
            if (cm != null) {
                clipboardManager = cm;
                cm.addPrimaryClipChangedListener(clipListener);
            }
        } catch (RuntimeException ignored) {
            // Ignore on restricted profiles.
        }
    }

    private void unregisterClipboardListener() {
        ClipboardManager cm = clipboardManager;
        clipboardManager = null;
        if (cm != null) {
            try {
                cm.removePrimaryClipChangedListener(clipListener);
            } catch (RuntimeException ignored) {
                // Ignore teardown errors.
            }
        }
    }

    private void attachImeBridge() {
        if (imeBridge != null && imeBridge.isAttachedToWindow()) {
            return;
        }
        ViewGroup content = findViewById(android.R.id.content);
        if (content == null) {
            return;
        }
        if (imeBridge == null) {
            imeBridge = new ImeBridgeView(this);
        }
        if (imeBridge.getParent() == null) {
            FrameLayout.LayoutParams lp = new FrameLayout.LayoutParams(1, 1);
            content.addView(imeBridge, lp);
        }
    }

    private void applySoftKeyboard(final boolean visible) {
        if (isFinishing() || isDestroyed()) {
            return;
        }
        attachImeBridge();
        final ImeBridgeView view = imeBridge;
        if (view == null) {
            return;
        }
        final InputMethodManager imm =
                (InputMethodManager) getSystemService(Context.INPUT_METHOD_SERVICE);
        if (visible) {
            view.setVisibility(View.VISIBLE);
            view.requestFocus();
            boolean shown = false;
            if (imm != null) {
                imm.restartInput(view);
                shown = imm.showSoftInput(view, InputMethodManager.SHOW_IMPLICIT);
            }
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                WindowInsetsController wic = getWindow().getInsetsController();
                if (wic != null) {
                    wic.show(WindowInsets.Type.ime());
                }
            }
            if (!shown) {
                // Retry once after view focus / window attachment settles (important on Quest 3 & API 33+).
                view.postDelayed(() -> {
                    if (!imeRequested || isFinishing() || isDestroyed()) {
                        return;
                    }
                    view.requestFocus();
                    if (imm != null) {
                        imm.restartInput(view);
                        imm.showSoftInput(view, InputMethodManager.SHOW_IMPLICIT);
                    }
                    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                        WindowInsetsController wic = getWindow().getInsetsController();
                        if (wic != null) {
                            wic.show(WindowInsets.Type.ime());
                        }
                    }
                }, 90);
            }
        } else {
            if (imm != null && view.getWindowToken() != null) {
                imm.hideSoftInputFromWindow(view.getWindowToken(), 0);
            }
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                WindowInsetsController wic = getWindow().getInsetsController();
                if (wic != null) {
                    wic.hide(WindowInsets.Type.ime());
                }
            }
            view.clearFocus();
        }
    }

    /**
     * Shows or hides the Android / Meta Quest virtual keyboard safely on the UI thread.
     */
    public static void setSoftKeyboard(final boolean visible) {
        imeRequested = visible;
        final RustFlowsActivity act = current.get();
        if (act == null || act.isFinishing() || act.isDestroyed()) {
            return;
        }
        act.runOnUiThread(() -> act.applySoftKeyboard(visible));
    }

    /**
     * Returns whether the activity window currently holds Android focus (required by ClipboardService).
     */
    public static boolean isWindowFocused() {
        return windowFocused;
    }

    /**
     * Monotonic clipboard generation bumped by {@link ClipboardManager.OnPrimaryClipChangedListener}
     * without reading clipboard contents.
     */
    public static int getClipboardGen() {
        return clipboardGen.get();
    }

    private void refreshDisplayMetrics() {
        int w = 0;
        int h = 0;
        WindowManager wm = (WindowManager) getSystemService(Context.WINDOW_SERVICE);
        if (wm != null) {
            try {
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                    Rect bounds = wm.getMaximumWindowMetrics().getBounds();
                    w = bounds.width();
                    h = bounds.height();
                } else {
                    DisplayMetrics dm = readLegacyMetrics(wm);
                    w = dm.widthPixels;
                    h = dm.heightPixels;
                }
            } catch (RuntimeException ignored) {
                // Fall back to resource metrics below.
            }
        }
        if (w <= 0 || h <= 0) {
            DisplayMetrics dm = getResources().getDisplayMetrics();
            w = dm.widthPixels;
            h = dm.heightPixels;
        }
        if (w > 0 && h > 0) {
            cachedWidth = w;
            cachedHeight = h;
        }
        float hz = 0f;
        try {
            Display display = null;
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                display = getDisplay();
            }
            if (display == null && wm != null) {
                @SuppressWarnings("deprecation")
                Display fallback = wm.getDefaultDisplay();
                display = fallback;
            }
            if (display != null) {
                hz = display.getRefreshRate();
            }
        } catch (RuntimeException ignored) {
            // Leave refresh rate as unknown (0).
        }
        if (hz >= 24f && hz <= 240f) {
            cachedRefreshHz = Math.round(hz);
        }
    }

    @SuppressWarnings("deprecation")
    private static DisplayMetrics readLegacyMetrics(WindowManager wm) {
        DisplayMetrics dm = new DisplayMetrics();
        Display display = wm.getDefaultDisplay();
        if (display != null) {
            display.getRealMetrics(dm);
        }
        return dm;
    }

    public static int getDisplayWidth() {
        return cachedWidth;
    }

    public static int getDisplayHeight() {
        return cachedHeight;
    }

    public static int getDisplayRefreshHz() {
        return cachedRefreshHz;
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
                RustFlowsCaptureService.clearLastError();
                Intent intent;
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
                    try {
                        intent = mpm.createScreenCaptureIntent(
                                MediaProjectionConfig.createConfigForDefaultDisplay());
                    } catch (RuntimeException ignored) {
                        intent = mpm.createScreenCaptureIntent();
                    }
                } else {
                    intent = mpm.createScreenCaptureIntent();
                }
                act.startActivityForResult(intent, REQ_MEDIA_PROJECTION);
            } catch (RuntimeException e) {
                Log.e("RustFlowsActivity", "Failed to launch MediaProjection prompt", e);
                RustFlowsCaptureService.recordError("无法弹出系统投屏授权框：" + e.getMessage());
            }
        });
        return true;
    }

    /**
     * Stops the active {@link RustFlowsCaptureService} foreground capture service if running.
     */
    public static void stopScreenCapture() {
        RustFlowsActivity act = current.get();
        if (act != null) {
            RustFlowsCaptureService.stopCapture(act);
        }
    }

    /**
     * Reports the exact accessibility status code ({@link AccessibilitySupport#STATUS_NOT_ENABLED}
     * through {@link AccessibilitySupport#STATUS_UNAVAILABLE}), distinguishing true service
     * binding, enabled-but-unbound settings, Android 13+/Horizon OS restricted-settings denial,
     * and VrShell-only relay dead-ends.
     */
    public static int getAccessibilityStatusCode() {
        boolean bound = RustFlowsAccessibilityService.isServiceEnabled();
        if (bound) {
            return AccessibilitySupport.STATUS_CONNECTED;
        }
        RustFlowsActivity act = current.get();
        if (act == null || act.isDestroyed()) {
            return AccessibilitySupport.STATUS_NOT_ENABLED;
        }
        boolean a11ySettingOn = false;
        String enabledList = null;
        try {
            a11ySettingOn =
                    Settings.Secure.getInt(
                                    act.getContentResolver(),
                                    Settings.Secure.ACCESSIBILITY_ENABLED,
                                    0)
                            == 1;
            enabledList =
                    Settings.Secure.getString(
                            act.getContentResolver(),
                            Settings.Secure.ENABLED_ACCESSIBILITY_SERVICES);
        } catch (RuntimeException ignored) {
            // Read-only probe failure falls through cleanly.
        }
        boolean restrictedDenied = isRestrictedSettingsDenied(act);
        List<AccessibilitySupport.LaunchCandidate> candidates = discoverAccessibilityCandidates(act);
        boolean hasUsableA11y = false;
        boolean hasUsableAppDetails = false;
        for (AccessibilitySupport.LaunchCandidate c : candidates) {
            if (!c.exported || AccessibilitySupport.isBlockedRelayComponent(c.packageName, c.className)) {
                continue;
            }
            if (c.targetKind == AccessibilitySupport.TARGET_APP_DETAILS) {
                hasUsableAppDetails = true;
            } else {
                hasUsableA11y = true;
            }
        }
        return AccessibilitySupport.classifyStatus(
                false,
                a11ySettingOn,
                enabledList,
                act.getPackageName(),
                RustFlowsAccessibilityService.class.getName(),
                restrictedDenied,
                hasUsableA11y,
                hasUsableAppDetails);
    }

    private static boolean isRestrictedSettingsDenied(Context ctx) {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) {
            return false;
        }
        try {
            AppOpsManager ops = (AppOpsManager) ctx.getSystemService(Context.APP_OPS_SERVICE);
            if (ops == null) {
                return false;
            }
            int mode =
                    ops.unsafeCheckOpNoThrow(
                            "android:access_restricted_settings",
                            Process.myUid(),
                            ctx.getPackageName());
            return mode == AppOpsManager.MODE_ERRORED || mode == AppOpsManager.MODE_IGNORED;
        } catch (RuntimeException ignored) {
            return false;
        }
    }

    private static Intent buildAccessibilityIntent(
            RustFlowsActivity act, AccessibilitySupport.LaunchCandidate candidate) {
        String pkg = act.getPackageName();
        ComponentName svcComp =
                new ComponentName(pkg, RustFlowsAccessibilityService.class.getName());
        String flatSvc = svcComp.flattenToString();
        Intent intent;
        if (candidate.targetKind == AccessibilitySupport.TARGET_APP_DETAILS) {
            intent = new Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS);
            intent.setData(Uri.parse("package:" + pkg));
            intent.setComponent(new ComponentName(candidate.packageName, candidate.className));
        } else if (candidate.targetKind == AccessibilitySupport.TARGET_SERVICE_DETAILS) {
            intent = new Intent();
            intent.setComponent(new ComponentName(candidate.packageName, candidate.className));
            intent.putExtra(Intent.EXTRA_COMPONENT_NAME, svcComp);
            intent.putExtra(":settings:fragment_args_key", flatSvc);
            Bundle args = new Bundle();
            args.putString(":settings:fragment_args_key", flatSvc);
            args.putParcelable("component_name", svcComp);
            intent.putExtra(":settings:show_fragment_args", args);
        } else {
            intent = new Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS);
            intent.setComponent(new ComponentName(candidate.packageName, candidate.className));
            intent.putExtra(":settings:fragment_args_key", flatSvc);
            Bundle args = new Bundle();
            args.putString(":settings:fragment_args_key", flatSvc);
            intent.putExtra(":settings:show_fragment_args", args);
        }
        intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
        return intent;
    }

    private static List<AccessibilitySupport.LaunchCandidate> discoverAccessibilityCandidates(
            RustFlowsActivity act) {
        List<AccessibilitySupport.LaunchCandidate> list = new ArrayList<>();
        PackageManager pm = act.getPackageManager();
        if (pm == null) {
            return list;
        }
        addExplicitCandidate(
                pm,
                list,
                AccessibilitySupport.TARGET_SERVICE_DETAILS,
                AccessibilitySupport.SETTINGS_PACKAGE,
                AccessibilitySupport.CLS_A11Y_DETAILS);
        addExplicitCandidate(
                pm,
                list,
                AccessibilitySupport.TARGET_A11Y_LIST,
                AccessibilitySupport.SETTINGS_PACKAGE,
                AccessibilitySupport.CLS_A11Y_LIST);
        addExplicitCandidate(
                pm,
                list,
                AccessibilitySupport.TARGET_APP_DETAILS,
                AccessibilitySupport.SETTINGS_PACKAGE,
                AccessibilitySupport.CLS_APP_DETAILS);
        addImplicitCandidates(
                pm,
                list,
                AccessibilitySupport.TARGET_IMPLICIT_A11Y,
                new Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS));
        addImplicitCandidates(
                pm,
                list,
                AccessibilitySupport.TARGET_APP_DETAILS,
                new Intent(
                        Settings.ACTION_APPLICATION_DETAILS_SETTINGS,
                        Uri.parse("package:" + act.getPackageName())));
        return list;
    }

    private static void addExplicitCandidate(
            PackageManager pm,
            List<AccessibilitySupport.LaunchCandidate> out,
            int kind,
            String pkg,
            String cls) {
        try {
            ActivityInfo info = pm.getActivityInfo(new ComponentName(pkg, cls), 0);
            if (info != null && info.enabled) {
                out.add(
                        new AccessibilitySupport.LaunchCandidate(
                                kind, info.packageName, info.name, info.exported));
            }
        } catch (PackageManager.NameNotFoundException | RuntimeException ignored) {
            // Component not exposed on this OS image.
        }
    }

    @SuppressWarnings("deprecation")
    private static void addImplicitCandidates(
            PackageManager pm,
            List<AccessibilitySupport.LaunchCandidate> out,
            int kind,
            Intent intent) {
        try {
            List<ResolveInfo> resolved =
                    pm.queryIntentActivities(intent, PackageManager.MATCH_DEFAULT_ONLY);
            if (resolved == null) {
                return;
            }
            for (ResolveInfo ri : resolved) {
                if (ri != null && ri.activityInfo != null && ri.activityInfo.enabled) {
                    out.add(
                            new AccessibilitySupport.LaunchCandidate(
                                    kind,
                                    ri.activityInfo.packageName,
                                    ri.activityInfo.name,
                                    ri.activityInfo.exported));
                }
            }
        } catch (RuntimeException ignored) {
            // Query blocked or unavailable.
        }
    }

    /**
     * Opens a verified, non-VrShell-relay Accessibility Details / Settings / App Details page so
     * the user can manually authorize restricted settings or enable the Accessibility service.
     *
     * @return one of {@link AccessibilitySupport#OPEN_UNAVAILABLE}..{@link
     *     AccessibilitySupport#OPEN_APP_DETAILS_FALLBACK}.
     */
    public static int openAccessibilitySettingsDetailed() {
        RustFlowsActivity act = current.get();
        if (act == null || act.isFinishing() || act.isDestroyed()) {
            return AccessibilitySupport.OPEN_UNAVAILABLE;
        }
        int status = getAccessibilityStatusCode();
        List<AccessibilitySupport.LaunchCandidate> candidates = discoverAccessibilityCandidates(act);
        List<AccessibilitySupport.LaunchCandidate> plan =
                AccessibilitySupport.planLaunchOrder(status, candidates);
        for (AccessibilitySupport.LaunchCandidate target : plan) {
            Intent intent = buildAccessibilityIntent(act, target);
            try {
                act.startActivity(intent);
                return AccessibilitySupport.outcomeForTarget(status, target.targetKind);
            } catch (RuntimeException e) {
                Log.w(
                        "RustFlowsActivity",
                        "Failed to open settings component "
                                + target.packageName
                                + "/"
                                + target.className
                                + ": "
                                + e.getMessage());
            }
        }
        return AccessibilitySupport.OPEN_UNAVAILABLE;
    }

    /**
     * Opens the system Accessibility Settings screen so the user can enable the gesture service.
     */
    public static boolean openAccessibilitySettings() {
        return openAccessibilitySettingsDetailed() != AccessibilitySupport.OPEN_UNAVAILABLE;
    }

    /**
     * Launches the Android / Horizon OS package installer for a verified APK inside
     * {@code <filesDir>/updates/}.
     *
     * @return {@code 1} if the installer was launched, {@code 2} if the system unknown-sources
     * settings screen was opened first, or {@code 0} on failure.
     */
    public static int installApk(String apkPath) {
        final RustFlowsActivity act = current.get();
        if (act == null || act.isFinishing() || act.isDestroyed() || apkPath == null) {
            return 0;
        }
        File target = new File(apkPath);
        File updatesDir = new File(act.getFilesDir(), "updates");
        String fileName;
        try {
            File canonicalDir = updatesDir.getCanonicalFile();
            File canonicalTarget = target.getCanonicalFile();
            File parent = canonicalTarget.getParentFile();
            if (parent == null
                    || !parent.equals(canonicalDir)
                    || !canonicalTarget.isFile()
                    || !canonicalTarget.getName().endsWith(".apk")) {
                return 0;
            }
            fileName = canonicalTarget.getName();
        } catch (IOException e) {
            return 0;
        }

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            try {
                if (!act.getPackageManager().canRequestPackageInstalls()) {
                    Intent perm = new Intent(
                            Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES,
                            Uri.parse("package:" + act.getPackageName()));
                    perm.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
                    act.startActivity(perm);
                    return 2;
                }
            } catch (RuntimeException ignored) {
                // Some Horizon OS / Android TV builds do not enforce or expose this screen; try direct install.
            }
        }

        Uri contentUri = new Uri.Builder()
                .scheme("content")
                .authority(RustFlowsApkProvider.AUTHORITY)
                .appendPath("updates")
                .appendPath(fileName)
                .build();
        Intent install = new Intent(Intent.ACTION_VIEW);
        install.setDataAndType(contentUri, "application/vnd.android.package-archive");
        install.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION | Intent.FLAG_ACTIVITY_NEW_TASK);
        try {
            act.startActivity(install);
            return 1;
        } catch (RuntimeException e) {
            return 0;
        }
    }

    public static void setKeepScreenOn(boolean enabled) {
        RustFlowsActivity act = current.get();
        if (act == null || act.isFinishing()) {
            return;
        }
        act.runOnUiThread(() -> {
            if (act.isFinishing() || act.getWindow() == null) {
                return;
            }
            if (enabled) {
                act.getWindow().addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
            } else {
                act.getWindow().clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
            }
        });
    }

    public static int getSystemVolumePacked() {
        RustFlowsActivity act = current.get();
        if (act == null) {
            return -1;
        }
        try {
            AudioManager am = (AudioManager) act.getSystemService(Context.AUDIO_SERVICE);
            if (am == null) {
                return -1;
            }
            int max = am.getStreamMaxVolume(AudioManager.STREAM_MUSIC);
            if (max <= 0) {
                return -1;
            }
            int cur = am.getStreamVolume(AudioManager.STREAM_MUSIC);
            int pct = Math.max(0, Math.min(100, (int) Math.round(cur * 100.0 / max)));
            boolean muted = am.isStreamMute(AudioManager.STREAM_MUSIC) || cur == 0;
            return pct | (muted ? 0x100 : 0);
        } catch (RuntimeException e) {
            return -1;
        }
    }

    public static int setSystemVolumePacked(int percent, int muted) {
        RustFlowsActivity act = current.get();
        if (act == null) {
            return -1;
        }
        try {
            AudioManager am = (AudioManager) act.getSystemService(Context.AUDIO_SERVICE);
            if (am == null) {
                return -1;
            }
            int max = am.getStreamMaxVolume(AudioManager.STREAM_MUSIC);
            if (max <= 0) {
                return -1;
            }
            if (muted >= 0) {
                am.adjustStreamVolume(
                        AudioManager.STREAM_MUSIC,
                        muted != 0 ? AudioManager.ADJUST_MUTE : AudioManager.ADJUST_UNMUTE,
                        0);
            }
            if (percent >= 0) {
                int target = (int) Math.round(Math.max(0, Math.min(100, percent)) * max / 100.0);
                am.setStreamVolume(AudioManager.STREAM_MUSIC, target, 0);
            }
            return getSystemVolumePacked();
        } catch (RuntimeException e) {
            return -1;
        }
    }

    @SuppressWarnings("deprecation")
    public static boolean wakeDisplay() {
        RustFlowsActivity act = current.get();
        if (act == null) {
            return false;
        }
        try {
            PowerManager pm = (PowerManager) act.getSystemService(Context.POWER_SERVICE);
            if (pm == null) {
                return false;
            }
            PowerManager.WakeLock wl = pm.newWakeLock(
                    PowerManager.SCREEN_BRIGHT_WAKE_LOCK | PowerManager.ACQUIRE_CAUSES_WAKEUP,
                    "rustflows:wake");
            wl.acquire(1500L);
            return true;
        } catch (RuntimeException e) {
            return false;
        }
    }

    public static void setSystemOrb(boolean enabled, boolean autoHide) {
        RustFlowsActivity act = current.get();
        if (act == null) {
            return;
        }
        act.getSharedPreferences(RustFlowsBootReceiver.PREFS_NAME, Context.MODE_PRIVATE)
                .edit()
                .putBoolean(RustFlowsBootReceiver.KEY_ORB_AUTO_HIDE, autoHide)
                .apply();
        if (enabled) {
            RustFlowsOrbService.startOrUpdate(act.getApplicationContext(), autoHide);
        } else {
            RustFlowsOrbService.stopOrb(act.getApplicationContext());
        }
    }

    public static boolean hasOverlayPermission() {
        RustFlowsActivity act = current.get();
        if (act == null) {
            return false;
        }
        return Build.VERSION.SDK_INT < Build.VERSION_CODES.M || Settings.canDrawOverlays(act);
    }

    public static boolean requestOverlayPermission() {
        RustFlowsActivity act = current.get();
        if (act == null || act.isFinishing()) {
            return false;
        }
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.M || Settings.canDrawOverlays(act)) {
            return true;
        }
        act.runOnUiThread(() -> {
            try {
                Intent intent = new Intent(
                        Settings.ACTION_MANAGE_OVERLAY_PERMISSION,
                        Uri.parse("package:" + act.getPackageName()));
                intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
                act.startActivity(intent);
            } catch (RuntimeException ignored) {
            }
        });
        return true;
    }

    public static void setBootAutostart(boolean enabled) {
        RustFlowsActivity act = current.get();
        if (act == null) {
            return;
        }
        act.getSharedPreferences(RustFlowsBootReceiver.PREFS_NAME, Context.MODE_PRIVATE)
                .edit()
                .putBoolean(RustFlowsBootReceiver.KEY_BOOT_AUTOSTART, enabled)
                .apply();
    }

    public static boolean isBootAutostartEnabled() {
        RustFlowsActivity act = current.get();
        if (act == null) {
            return false;
        }
        return act.getSharedPreferences(RustFlowsBootReceiver.PREFS_NAME, Context.MODE_PRIVATE)
                .getBoolean(RustFlowsBootReceiver.KEY_BOOT_AUTOSTART, false);
    }

    public static void moveAppToBackground() {
        RustFlowsActivity act = current.get();
        if (act == null || act.isFinishing()) {
            return;
        }
        act.runOnUiThread(() -> {
            try {
                act.moveTaskToBack(true);
            } catch (RuntimeException ignored) {
            }
        });
    }

    /**
     * Enables or disables Android / Quest privacy dimming: lowers physical panel backlight to
     * minimum ({@code screenBrightness = 0.0f}) via system overlay (or activity window fallback)
     * while MediaProjection continues streaming crisp full-brightness frames.
     */
    public static boolean setPrivacyScreen(boolean enabled) {
        privacyScreenActive = enabled;
        boolean overlayApplied = RustFlowsOrbService.setPrivacyDim(enabled);
        RustFlowsActivity act = current.get();
        if (act != null && !act.isFinishing()) {
            act.runOnUiThread(() -> {
                if (act.isFinishing() || act.getWindow() == null) {
                    return;
                }
                WindowManager.LayoutParams lp = act.getWindow().getAttributes();
                lp.screenBrightness = enabled
                        ? 0.0f
                        : WindowManager.LayoutParams.BRIGHTNESS_OVERRIDE_NONE;
                act.getWindow().setAttributes(lp);
            });
            return true;
        }
        return overlayApplied;
    }

    public static boolean isPrivacyScreenActive() {
        return privacyScreenActive || RustFlowsOrbService.isPrivacyDimActive();
    }

    public static void updateRemoteCursor(float x, float y) {
        RustFlowsOrbService.updateRemoteCursor(x, y);
    }

    public static void hideRemoteCursor() {
        RustFlowsOrbService.hideRemoteCursor();
    }

    public static boolean openFilePicker() {
        RustFlowsActivity act = current.get();
        if (act == null || act.isFinishing()) {
            return false;
        }
        Intent intent = new Intent(Intent.ACTION_OPEN_DOCUMENT);
        intent.addCategory(Intent.CATEGORY_OPENABLE);
        intent.setType("*/*");
        intent.putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true);
        act.runOnUiThread(() -> {
            if (!act.isFinishing()) {
                try {
                    act.startActivityForResult(intent, REQ_PICK_FILES);
                } catch (RuntimeException ignored) {
                    // Document picker unavailable on this device.
                }
            }
        });
        return true;
    }

    public static boolean openLocalFile(String rawPath) {
        RustFlowsActivity act = current.get();
        if (act == null || act.isFinishing() || rawPath == null || rawPath.isEmpty()) {
            return false;
        }
        File src = new File(rawPath);
        if (!src.isFile()) {
            return false;
        }
        try {
            File dlDir = new File(act.getFilesDir(), "downloads");
            if (!dlDir.isDirectory() && !dlDir.mkdirs()) {
                return false;
            }
            String safeName = sanitizeFilename(src.getName());
            File exposed = new File(dlDir, safeName);
            if (!src.getCanonicalFile().equals(exposed.getCanonicalFile())) {
                copyFileBytes(src, exposed);
            }
            Uri uri = new Uri.Builder()
                    .scheme("content")
                    .authority(RustFlowsApkProvider.AUTHORITY)
                    .appendPath("downloads")
                    .appendPath(exposed.getName())
                    .build();
            String mime = act.getContentResolver().getType(uri);
            Intent view = new Intent(Intent.ACTION_VIEW);
            view.setDataAndType(uri, mime != null ? mime : "*/*");
            view.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION | Intent.FLAG_ACTIVITY_NEW_TASK);
            act.startActivity(view);
            return true;
        } catch (IOException | RuntimeException e) {
            return false;
        }
    }

    public static byte[] readClipboardPng() {
        RustFlowsActivity act = current.get();
        if (act == null || !windowFocused) {
            return null;
        }
        try {
            ClipboardManager cm = (ClipboardManager) act.getSystemService(Context.CLIPBOARD_SERVICE);
            if (cm == null || !cm.hasPrimaryClip()) {
                return null;
            }
            ClipData clip = cm.getPrimaryClip();
            if (clip == null || clip.getItemCount() == 0) {
                return null;
            }
            Uri uri = clip.getItemAt(0).getUri();
            if (uri == null) {
                return null;
            }
            String mime = act.getContentResolver().getType(uri);
            if (mime == null || !mime.startsWith("image/")) {
                return null;
            }
            try (InputStream in = act.getContentResolver().openInputStream(uri)) {
                if (in == null) {
                    return null;
                }
                Bitmap bmp = BitmapFactory.decodeStream(in);
                if (bmp == null) {
                    return null;
                }
                ByteArrayOutputStream out = new ByteArrayOutputStream();
                bmp.compress(Bitmap.CompressFormat.PNG, 100, out);
                bmp.recycle();
                return out.toByteArray();
            }
        } catch (IOException | RuntimeException e) {
            return null;
        }
    }

    public static boolean writeClipboardPng(byte[] png) {
        RustFlowsActivity act = current.get();
        if (act == null || png == null || png.length == 0) {
            return false;
        }
        try {
            File dir = new File(act.getFilesDir(), "clipboard");
            if (!dir.isDirectory() && !dir.mkdirs()) {
                return false;
            }
            File out = new File(dir, "clip.png");
            try (FileOutputStream fos = new FileOutputStream(out)) {
                fos.write(png);
            }
            Uri uri = new Uri.Builder()
                    .scheme("content")
                    .authority(RustFlowsApkProvider.AUTHORITY)
                    .appendPath("clipboard")
                    .appendPath("clip.png")
                    .build();
            ClipboardManager cm = (ClipboardManager) act.getSystemService(Context.CLIPBOARD_SERVICE);
            if (cm == null) {
                return false;
            }
            ClipData clip = ClipData.newUri(act.getContentResolver(), "RustFlows Image", uri);
            cm.setPrimaryClip(clip);
            return true;
        } catch (IOException | RuntimeException e) {
            return false;
        }
    }

    private static String sanitizeFilename(String name) {
        if (name == null || name.isEmpty()) {
            return "file.bin";
        }
        String clean = name.replace('/', '_').replace('\\', '_').replace("..", "_").trim();
        return clean.isEmpty() ? "file.bin" : clean;
    }

    private static void copyFileBytes(File src, File dst) throws IOException {
        try (InputStream in = new java.io.FileInputStream(src);
             FileOutputStream out = new FileOutputStream(dst)) {
            byte[] buf = new byte[65536];
            int n;
            while ((n = in.read(buf)) > 0) {
                out.write(buf, 0, n);
            }
        }
    }

    private String stagePickedUri(Uri uri, int index) {
        if (uri == null) {
            return null;
        }
        String displayName = null;
        try (Cursor c = getContentResolver().query(uri, null, null, null, null)) {
            if (c != null && c.moveToFirst()) {
                int col = c.getColumnIndex(OpenableColumns.DISPLAY_NAME);
                if (col >= 0) {
                    displayName = c.getString(col);
                }
            }
        } catch (RuntimeException ignored) {
            // Fall back to URI last path segment.
        }
        if (displayName == null || displayName.isEmpty()) {
            displayName = uri.getLastPathSegment();
        }
        String safe = sanitizeFilename(displayName);
        if (safe.equals("file.bin")) {
            safe = "upload_" + index + ".bin";
        }
        File dir = new File(getCacheDir(), "upload_staging");
        if (!dir.isDirectory() && !dir.mkdirs()) {
            return null;
        }
        File dst = new File(dir, safe);
        try (InputStream in = getContentResolver().openInputStream(uri);
             FileOutputStream out = new FileOutputStream(dst)) {
            if (in == null) {
                return null;
            }
            byte[] buf = new byte[65536];
            int n;
            while ((n = in.read(buf)) > 0) {
                out.write(buf, 0, n);
            }
            return dst.getAbsolutePath();
        } catch (IOException | RuntimeException e) {
            return null;
        }
    }

    @Override
    @SuppressWarnings("deprecation")
    protected void onActivityResult(int requestCode, int resultCode, Intent data) {
        super.onActivityResult(requestCode, resultCode, data);
        if (requestCode == REQ_MEDIA_PROJECTION) {
            if (resultCode == RESULT_OK && data != null) {
                RustFlowsCaptureService.clearLastError();
                Intent svc = new Intent(this, RustFlowsCaptureService.class);
                svc.putExtra(RustFlowsCaptureService.EXTRA_RESULT_CODE, resultCode);
                svc.putExtra(RustFlowsCaptureService.EXTRA_DATA, data);
                try {
                    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                        startForegroundService(svc);
                    } else {
                        startService(svc);
                    }
                } catch (RuntimeException e) {
                    Log.e("RustFlowsActivity", "Failed to start RustFlowsCaptureService", e);
                    RustFlowsCaptureService.recordError("启动屏幕采集前台服务失败：" + e.getMessage());
                }
            } else {
                Log.w("RustFlowsActivity", "MediaProjection consent denied/cancelled: resultCode=" + resultCode);
                RustFlowsCaptureService.recordError("手机 / Quest 端取消了投屏授权，请在对端点击「立即授权投屏」或重新连接");
            }
        } else if (requestCode == REQ_PICK_FILES && resultCode == RESULT_OK && data != null) {
            List<Uri> uris = new ArrayList<>();
            ClipData clip = data.getClipData();
            if (clip != null) {
                for (int i = 0; i < clip.getItemCount(); i++) {
                    Uri u = clip.getItemAt(i).getUri();
                    if (u != null) {
                        uris.add(u);
                    }
                }
            } else if (data.getData() != null) {
                uris.add(data.getData());
            }
            if (!uris.isEmpty()) {
                new Thread(() -> {
                    List<String> staged = new ArrayList<>();
                    for (int i = 0; i < uris.size(); i++) {
                        String p = stagePickedUri(uris.get(i), i);
                        if (p != null) {
                            staged.add(p);
                        }
                    }
                    if (!staged.isEmpty()) {
                        try {
                            nativeOnFilesPicked(staged.toArray(new String[0]));
                        } catch (UnsatisfiedLinkError ignored) {
                            // Native library not yet bound.
                        }
                    }
                }, "rustflows-stage-upload").start();
            }
        }
    }

    private static void emitCommit(String text) {
        if (text == null || text.isEmpty()) {
            return;
        }
        try {
            nativeOnImeCommit(text.getBytes(StandardCharsets.UTF_8));
        } catch (UnsatisfiedLinkError ignored) {
            // Native library not yet bound.
        }
    }

    private static void emitKey(int keyCode, int count) {
        if (count <= 0) {
            return;
        }
        try {
            nativeOnImeKey(keyCode, Math.min(count, 64));
        } catch (UnsatisfiedLinkError ignored) {
            // Native library not yet bound.
        }
    }

    /**
     * Invisible 1x1 text-editor host view that connects Android / Meta Quest IME keyboards to Rust
     * without intercepting pointer or touch events destined for {@link NativeActivity}.
     */
    private static final class ImeBridgeView extends View {
        ImeBridgeView(Context context) {
            super(context);
            setFocusable(true);
            setFocusableInTouchMode(true);
            setClickable(false);
            setLongClickable(false);
            setAlpha(0f);
        }

        @Override
        public boolean onCheckIsTextEditor() {
            return true;
        }

        @Override
        public InputConnection onCreateInputConnection(EditorInfo outAttrs) {
            outAttrs.inputType = InputType.TYPE_CLASS_TEXT;
            outAttrs.imeOptions = EditorInfo.IME_FLAG_NO_EXTRACT_UI
                    | EditorInfo.IME_FLAG_NO_FULLSCREEN
                    | EditorInfo.IME_ACTION_DONE;
            return new ImeConnection(this);
        }
    }

    private static final class ImeConnection extends BaseInputConnection {
        private String composing = "";

        ImeConnection(View targetView) {
            super(targetView, false);
        }

        private void flushComposing() {
            if (!composing.isEmpty()) {
                String pending = composing;
                composing = "";
                emitCommit(pending);
            }
        }

        @Override
        public boolean setComposingText(CharSequence text, int newCursorPosition) {
            composing = (text != null) ? text.toString() : "";
            return true;
        }

        @Override
        public boolean finishComposingText() {
            flushComposing();
            return true;
        }

        @Override
        public boolean commitText(CharSequence text, int newCursorPosition) {
            composing = "";
            if (text != null && text.length() > 0) {
                emitCommit(text.toString());
            }
            return true;
        }

        @Override
        public boolean deleteSurroundingText(int beforeLength, int afterLength) {
            composing = "";
            if (beforeLength > 0) {
                emitKey(IME_KEY_BACKSPACE, beforeLength);
            }
            if (afterLength > 0) {
                emitKey(IME_KEY_DELETE, afterLength);
            }
            return true;
        }

        @Override
        public boolean deleteSurroundingTextInCodePoints(int beforeLength, int afterLength) {
            return deleteSurroundingText(beforeLength, afterLength);
        }

        @Override
        public boolean performEditorAction(int editorAction) {
            flushComposing();
            emitKey(IME_KEY_ENTER, 1);
            return true;
        }

        @Override
        public boolean sendKeyEvent(KeyEvent event) {
            if (event == null) {
                return false;
            }
            int code = event.getKeyCode();
            if (code == KeyEvent.KEYCODE_BACK
                    || code == KeyEvent.KEYCODE_VOLUME_UP
                    || code == KeyEvent.KEYCODE_VOLUME_DOWN
                    || code == KeyEvent.KEYCODE_VOLUME_MUTE) {
                return super.sendKeyEvent(event);
            }
            int action = event.getAction();
            if (action == KeyEvent.ACTION_MULTIPLE) {
                @SuppressWarnings("deprecation")
                String chars = event.getCharacters();
                if (chars != null && !chars.isEmpty()) {
                    composing = "";
                    emitCommit(chars);
                    return true;
                }
            }
            if (action != KeyEvent.ACTION_DOWN) {
                return true;
            }
            switch (code) {
                case KeyEvent.KEYCODE_DEL:
                    if (!composing.isEmpty()) {
                        composing = composing.substring(0, composing.length() - 1);
                    } else {
                        emitKey(IME_KEY_BACKSPACE, 1);
                    }
                    return true;
                case KeyEvent.KEYCODE_FORWARD_DEL:
                    composing = "";
                    emitKey(IME_KEY_DELETE, 1);
                    return true;
                case KeyEvent.KEYCODE_ENTER:
                case KeyEvent.KEYCODE_NUMPAD_ENTER:
                    flushComposing();
                    emitKey(IME_KEY_ENTER, 1);
                    return true;
                case KeyEvent.KEYCODE_TAB:
                    flushComposing();
                    emitKey(IME_KEY_TAB, 1);
                    return true;
                case KeyEvent.KEYCODE_ESCAPE:
                    composing = "";
                    emitKey(IME_KEY_ESCAPE, 1);
                    return true;
                case KeyEvent.KEYCODE_DPAD_LEFT:
                    flushComposing();
                    emitKey(IME_KEY_LEFT, 1);
                    return true;
                case KeyEvent.KEYCODE_DPAD_RIGHT:
                    flushComposing();
                    emitKey(IME_KEY_RIGHT, 1);
                    return true;
                case KeyEvent.KEYCODE_DPAD_UP:
                    flushComposing();
                    emitKey(IME_KEY_UP, 1);
                    return true;
                case KeyEvent.KEYCODE_DPAD_DOWN:
                    flushComposing();
                    emitKey(IME_KEY_DOWN, 1);
                    return true;
                default:
                    int uni = event.getUnicodeChar();
                    if (uni > 0 && !Character.isISOControl(uni)) {
                        flushComposing();
                        emitCommit(new String(Character.toChars(uni)));
                        return true;
                    }
                    return false;
            }
        }
    }
}
