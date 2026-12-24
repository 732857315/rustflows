package dev.rustflows;

import android.app.Activity;
import android.content.Context;
import android.content.Intent;
import android.graphics.Bitmap;
import android.graphics.Canvas;
import android.graphics.Color;
import android.graphics.ColorMatrix;
import android.graphics.ColorMatrixColorFilter;
import android.graphics.Matrix;
import android.graphics.Paint;
import android.graphics.RadialGradient;
import android.graphics.RectF;
import android.graphics.Shader;
import android.graphics.drawable.GradientDrawable;
import android.os.Build;
import android.os.Bundle;
import android.os.SystemClock;
import android.text.InputType;
import android.util.TypedValue;
import android.view.Gravity;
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
import android.widget.HorizontalScrollView;
import android.widget.LinearLayout;
import android.widget.TextView;

import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.util.Map;
import java.util.concurrent.ConcurrentHashMap;

/**
 * Independent floating 3D spatial panel for Meta Quest (Horizon OS) &amp; Android multi-window.
 *
 * <p>Each popped-out remote screen runs in its own resizable spatial window in Horizon OS so the
 * user can arrange multiple remote PCs or multiple monitors of the same PC freely around their
 * 3D workspace, while tuning brightness, contrast, saturation, color temperature, rotation, zoom,
 * pan, fit/fill, trackpad mode, and virtual keyboard right on each panel.
 */
public class RustFlowsPanelActivity extends Activity {
    static {
        System.loadLibrary("rustflows");
    }

    private static final String EXTRA_SLOT = "slot";
    private static final String EXTRA_TITLE = "title";

    // Property adjustment codes shared with rf-sys-android/src/host.rs.
    private static final int PROP_BRIGHTNESS = 1;
    private static final int PROP_CONTRAST = 2;
    private static final int PROP_ZOOM = 3;
    private static final int PROP_ROTATE = 4;
    private static final int PROP_TOGGLE_FIT_FILL = 5;
    private static final int PROP_TOGGLE_TRACKPAD = 6;
    private static final int PROP_TOGGLE_KEYBOARD = 7;
    private static final int PROP_CYCLE_COLOR_TEMP = 8;
    private static final int PROP_RESET = 9;
    private static final int PROP_TOGGLE_PRIVACY = 10;
    private static final int PROP_CYCLE_CURVATURE = 11;
    private static final int PROP_SATURATION = 12;

    private static final long PANEL_LAUNCH_GRACE_MS = 3_000L;

    private static final ConcurrentHashMap<Integer, RustFlowsPanelActivity> OPEN_PANELS =
            new ConcurrentHashMap<>();
    private static final ConcurrentHashMap<Integer, Long> PENDING_PANEL_LAUNCHES =
            new ConcurrentHashMap<>();

    private static native void nativeOnPanelPointer(int slot, float nx, float ny);

    private static native void nativeOnPanelButton(int slot, int button, boolean pressed);

    private static native void nativeOnPanelWheel(int slot, int dx, int dy);

    private static native void nativeOnPanelKey(int slot, int usage, boolean pressed);

    private static native void nativeOnPanelText(int slot, byte[] utf8);

    private static native void nativeOnPanelProp(int slot, int kind, int delta);

    private static native void nativeOnPanelFocused(int slot);

    private static native void nativeOnPanelClosed(int slot);

    private int slot = 0;
    private PanelCanvasView canvasView;
    private LinearLayout topBar;
    private TextView titleView;
    private TextView subtitleView;
    private TextView pullPill;
    private TextView btnFill;
    private TextView btnTrackpad;
    private TextView btnCurvature;
    private TextView btnPrivacy;
    private PanelImeView imeView;
    private boolean barVisible = false;
    private boolean imeVisible = false;
    private int lastMouseButtons = 0;

    // Live per-screen visual & interaction properties synced from Rust.
    private volatile int propBrightness = 0;
    private volatile int propContrast = 100;
    private volatile int propSaturation = 100;
    private volatile int propColorTemp = 0;
    private volatile int propRotation = 0;
    private volatile int propZoomPct = 100;
    private volatile int propPanXMilli = 0;
    private volatile int propPanYMilli = 0;
    private volatile boolean propFill = false;
    private volatile boolean propTrackpad = false;
    private volatile boolean propReadOnly = false;
    private volatile int propCurvature = 0;

    public static boolean openPanel(int slot, String title) {
        if (slot < 0 || slot >= 8) {
            return false;
        }
        RustFlowsPanelActivity existing = OPEN_PANELS.get(slot);
        if (existing != null && !existing.isFinishing()) {
            return true;
        }
        RustFlowsActivity host = RustFlowsActivity.currentActivity();
        if (host == null || host.isFinishing()) {
            return false;
        }
        Intent intent = new Intent(host, RustFlowsPanelActivity.class);
        intent.putExtra(EXTRA_SLOT, slot);
        intent.putExtra(EXTRA_TITLE, title != null ? title : ("屏幕 " + (slot + 1)));
        intent.addFlags(
                Intent.FLAG_ACTIVITY_NEW_TASK
                        | Intent.FLAG_ACTIVITY_MULTIPLE_TASK
                        | Intent.FLAG_ACTIVITY_LAUNCH_ADJACENT);
        PENDING_PANEL_LAUNCHES.put(slot, SystemClock.uptimeMillis());
        host.runOnUiThread(() -> {
            if (!host.isFinishing()) {
                try {
                    host.startActivity(intent);
                } catch (RuntimeException ignored) {
                    PENDING_PANEL_LAUNCHES.remove(slot);
                }
            } else {
                PENDING_PANEL_LAUNCHES.remove(slot);
            }
        });
        return true;
    }

    public static void closePanel(int slot) {
        PENDING_PANEL_LAUNCHES.remove(slot);
        RustFlowsPanelActivity act = OPEN_PANELS.remove(slot);
        if (act != null && !act.isFinishing()) {
            act.runOnUiThread(act::finish);
        }
    }

    public static void closeAllPanels() {
        PENDING_PANEL_LAUNCHES.clear();
        for (Map.Entry<Integer, RustFlowsPanelActivity> e : OPEN_PANELS.entrySet()) {
            RustFlowsPanelActivity act = e.getValue();
            if (act != null && !act.isFinishing()) {
                act.runOnUiThread(act::finish);
            }
        }
        OPEN_PANELS.clear();
    }

    public static boolean isPanelOpen(int slot) {
        RustFlowsPanelActivity act = OPEN_PANELS.get(slot);
        if (act != null && !act.isFinishing() && !act.isDestroyed()) {
            return true;
        }
        Long launchAt = PENDING_PANEL_LAUNCHES.get(slot);
        if (launchAt != null) {
            if (SystemClock.uptimeMillis() - launchAt <= PANEL_LAUNCH_GRACE_MS) {
                return true;
            }
            PENDING_PANEL_LAUNCHES.remove(slot, launchAt);
        }
        return false;
    }

    public static void updatePanelMeta(
            int slot,
            String title,
            String subtitle,
            int brightness,
            int contrast,
            int saturation,
            int colorTemp,
            int sharpness,
            int rotationDeg,
            int zoomPct,
            int panXMilli,
            int panYMilli,
            int fill,
            int trackpad,
            int readOnly,
            int curvature) {
        RustFlowsPanelActivity act = OPEN_PANELS.get(slot);
        if (act == null || act.isFinishing()) {
            return;
        }
        act.propBrightness = brightness;
        act.propContrast = contrast;
        act.propSaturation = saturation;
        act.propColorTemp = colorTemp;
        act.propRotation = rotationDeg;
        act.propZoomPct = Math.max(100, zoomPct);
        act.propPanXMilli = panXMilli;
        act.propPanYMilli = panYMilli;
        act.propFill = fill != 0;
        act.propTrackpad = trackpad != 0;
        act.propReadOnly = readOnly != 0;
        act.propCurvature = curvature;
        act.runOnUiThread(() -> {
            if (act.isFinishing()) {
                return;
            }
            if (title != null && act.titleView != null) {
                act.titleView.setText(title);
                act.setTitle(title);
            }
            if (subtitle != null && act.subtitleView != null) {
                act.subtitleView.setText(subtitle);
            }
            act.refreshButtonStates(subtitle != null && subtitle.contains("防窥中"));
            if (act.canvasView != null) {
                act.canvasView.rebuildColorFilter();
                act.canvasView.invalidate();
            }
        });
    }

    public static boolean pushPanelFrame(int slot, int width, int height, byte[] bgra) {
        RustFlowsPanelActivity act = OPEN_PANELS.get(slot);
        if (act == null || act.isFinishing() || act.isDestroyed() || act.canvasView == null) {
            return false;
        }
        return act.canvasView.updateFrame(width, height, bgra);
    }

    public static boolean pushPanelFrameDirect(int slot, int width, int height, ByteBuffer bgra) {
        RustFlowsPanelActivity act = OPEN_PANELS.get(slot);
        if (act == null || act.isFinishing() || act.isDestroyed() || act.canvasView == null) {
            return false;
        }
        return act.canvasView.updateFrameDirect(width, height, bgra);
    }

    /**
     * Pushes sparse dirty rectangles {@code rects = [x0, y0, w0, h0, ...]} from a Direct BGRA
     * frame into the open panel without converting unchanged pixels.
     */
    public static boolean pushPanelFrameRectsDirect(
            int slot, int width, int height, ByteBuffer bgra, int[] rects) {
        RustFlowsPanelActivity act = OPEN_PANELS.get(slot);
        if (act == null || act.isFinishing() || act.isDestroyed() || act.canvasView == null) {
            return false;
        }
        return act.canvasView.updateFrameRectsDirect(width, height, bgra, rects);
    }

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        getWindow().addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
        slot = getIntent() != null ? getIntent().getIntExtra(EXTRA_SLOT, 0) : 0;
        String initialTitle =
                getIntent() != null ? getIntent().getStringExtra(EXTRA_TITLE) : null;
        if (initialTitle == null || initialTitle.isEmpty()) {
            initialTitle = "RustFlows 屏 " + (slot + 1);
        }
        setTitle(initialTitle);
        PENDING_PANEL_LAUNCHES.remove(slot);
        OPEN_PANELS.put(slot, this);

        FrameLayout root = new FrameLayout(this);
        root.setBackgroundColor(Color.BLACK);

        canvasView = new PanelCanvasView(this);
        root.addView(
                canvasView,
                new FrameLayout.LayoutParams(
                        ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));

        imeView = new PanelImeView(this);
        root.addView(imeView, new FrameLayout.LayoutParams(1, 1));

        topBar = buildTopBar(initialTitle);
        topBar.setVisibility(View.GONE);
        FrameLayout.LayoutParams barLp =
                new FrameLayout.LayoutParams(
                        ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        barLp.gravity = Gravity.TOP;
        root.addView(topBar, barLp);

        pullPill = buildButton("▾", 0x66111827, v -> setBarVisible(true));
        pullPill.setVisibility(View.VISIBLE);
        FrameLayout.LayoutParams pillLp =
                new FrameLayout.LayoutParams(
                        ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        pillLp.gravity = Gravity.TOP | Gravity.CENTER_HORIZONTAL;
        pillLp.topMargin = dp(4);
        root.addView(pullPill, pillLp);

        setContentView(root);
    }

    private LinearLayout buildTopBar(String initialTitle) {
        LinearLayout bar = new LinearLayout(this);
        bar.setOrientation(LinearLayout.HORIZONTAL);
        bar.setGravity(Gravity.CENTER_VERTICAL);
        bar.setBackgroundColor(0xCC0F172A);
        bar.setPadding(dp(10), dp(6), dp(10), dp(6));

        LinearLayout info = new LinearLayout(this);
        info.setOrientation(LinearLayout.VERTICAL);
        titleView = new TextView(this);
        titleView.setText(initialTitle);
        titleView.setTextColor(0xFFF8FAFC);
        titleView.setTextSize(TypedValue.COMPLEX_UNIT_SP, 13);
        subtitleView = new TextView(this);
        subtitleView.setText("连接中…");
        subtitleView.setTextColor(0xFF94A3B8);
        subtitleView.setTextSize(TypedValue.COMPLEX_UNIT_SP, 11);
        info.addView(titleView);
        info.addView(subtitleView);
        LinearLayout.LayoutParams infoLp =
                new LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f);
        bar.addView(info, infoLp);

        HorizontalScrollView scroll = new HorizontalScrollView(this);
        scroll.setHorizontalScrollBarEnabled(false);
        LinearLayout actions = new LinearLayout(this);
        actions.setOrientation(LinearLayout.HORIZONTAL);
        actions.setGravity(Gravity.CENTER_VERTICAL);
        actions.addView(buildButton("亮-", 0xFF1E293B, v -> emitProp(PROP_BRIGHTNESS, -1)));
        actions.addView(buildButton("亮+", 0xFF1E293B, v -> emitProp(PROP_BRIGHTNESS, 1)));
        actions.addView(buildButton("对-", 0xFF1E293B, v -> emitProp(PROP_CONTRAST, -1)));
        actions.addView(buildButton("对+", 0xFF1E293B, v -> emitProp(PROP_CONTRAST, 1)));
        actions.addView(buildButton("饱和", 0xFF1E293B, v -> emitProp(PROP_SATURATION, 0)));
        actions.addView(buildButton("护眼", 0xFF1E293B, v -> emitProp(PROP_CYCLE_COLOR_TEMP, 1)));
        btnCurvature = buildButton("环幕", 0xFF1E293B, v -> emitProp(PROP_CYCLE_CURVATURE, 1));
        actions.addView(btnCurvature);
        actions.addView(buildButton("缩放", 0xFF1E293B, v -> emitProp(PROP_ZOOM, 0)));
        actions.addView(buildButton("旋转", 0xFF1E293B, v -> emitProp(PROP_ROTATE, 1)));
        btnFill = buildButton("填满", 0xFF1E293B, v -> emitProp(PROP_TOGGLE_FIT_FILL, 1));
        actions.addView(btnFill);
        btnPrivacy = buildButton("防窥", 0xFF1E293B, v -> emitProp(PROP_TOGGLE_PRIVACY, 1));
        actions.addView(btnPrivacy);
        btnTrackpad = buildButton("触控", 0xFF1E293B, v -> emitProp(PROP_TOGGLE_TRACKPAD, 1));
        actions.addView(btnTrackpad);
        actions.addView(buildButton("右键", 0xFF1E293B, v -> {
            emitButton(2, true);
            emitButton(2, false);
        }));
        actions.addView(buildButton("键盘", 0xFF2563EB, v -> toggleSoftKeyboard()));
        actions.addView(buildButton("重置", 0xFF1E293B, v -> emitProp(PROP_RESET, 0)));
        actions.addView(buildButton("收起栏", 0xFF1E293B, v -> setBarVisible(false)));
        actions.addView(buildButton("收回", 0xFF991B1B, v -> finish()));
        scroll.addView(actions);
        bar.addView(
                scroll,
                new LinearLayout.LayoutParams(
                        ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT));
        return bar;
    }

    private TextView buildButton(String label, int bgColor, View.OnClickListener listener) {
        TextView tv = new TextView(this);
        tv.setText(label);
        tv.setTextColor(Color.WHITE);
        tv.setTextSize(TypedValue.COMPLEX_UNIT_SP, 12);
        tv.setPadding(dp(9), dp(5), dp(9), dp(5));
        GradientDrawable bg = new GradientDrawable();
        bg.setColor(bgColor);
        bg.setCornerRadius(dp(8));
        tv.setBackground(bg);
        LinearLayout.LayoutParams lp =
                new LinearLayout.LayoutParams(
                        ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        lp.leftMargin = dp(5);
        tv.setLayoutParams(lp);
        tv.setOnClickListener(listener);
        return tv;
    }

    private void setBarVisible(boolean show) {
        barVisible = show;
        if (topBar != null) {
            topBar.setVisibility(show ? View.VISIBLE : View.GONE);
        }
        if (pullPill != null) {
            pullPill.setVisibility(show ? View.GONE : View.VISIBLE);
        }
    }

    private void setButtonActive(TextView btn, boolean active) {
        if (btn == null) {
            return;
        }
        GradientDrawable bg = new GradientDrawable();
        bg.setColor(active ? 0xFF2563EB : 0xFF1E293B);
        bg.setCornerRadius(dp(8));
        btn.setBackground(bg);
    }

    private void refreshButtonStates(boolean privacyActive) {
        setButtonActive(btnFill, propFill);
        setButtonActive(btnTrackpad, propTrackpad);
        setButtonActive(btnCurvature, propCurvature > 0);
        setButtonActive(btnPrivacy, privacyActive);
    }

    private void setSoftKeyboard(boolean visible) {
        imeVisible = visible;
        InputMethodManager imm = (InputMethodManager) getSystemService(Context.INPUT_METHOD_SERVICE);
        if (imeView == null) {
            return;
        }
        if (visible) {
            imeView.setVisibility(View.VISIBLE);
            imeView.requestFocus();
            boolean shown = false;
            if (imm != null) {
                imm.restartInput(imeView);
                shown = imm.showSoftInput(imeView, InputMethodManager.SHOW_IMPLICIT);
            }
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                WindowInsetsController wic = getWindow().getInsetsController();
                if (wic != null) {
                    wic.show(WindowInsets.Type.ime());
                }
            }
            if (!shown) {
                final InputMethodManager immRetry = imm;
                imeView.postDelayed(() -> {
                    if (!imeVisible || isFinishing() || isDestroyed() || imeView == null) {
                        return;
                    }
                    imeView.requestFocus();
                    if (immRetry != null) {
                        immRetry.restartInput(imeView);
                        immRetry.showSoftInput(imeView, InputMethodManager.SHOW_IMPLICIT);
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
            if (imm != null && imeView.getWindowToken() != null) {
                imm.hideSoftInputFromWindow(imeView.getWindowToken(), 0);
            }
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                WindowInsetsController wic = getWindow().getInsetsController();
                if (wic != null) {
                    wic.hide(WindowInsets.Type.ime());
                }
            }
            imeView.clearFocus();
        }
    }

    private void toggleSoftKeyboard() {
        boolean currentlyShown = imeVisible;
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            WindowInsets insets = getWindow().getDecorView().getRootWindowInsets();
            if (insets != null) {
                currentlyShown = insets.isVisible(WindowInsets.Type.ime());
            }
        }
        setSoftKeyboard(!currentlyShown);
    }

    private int dp(int v) {
        return Math.round(v * getResources().getDisplayMetrics().density);
    }

    @Override
    public void onWindowFocusChanged(boolean hasFocus) {
        super.onWindowFocusChanged(hasFocus);
        if (hasFocus) {
            try {
                nativeOnPanelFocused(slot);
            } catch (UnsatisfiedLinkError ignored) {
                // Native library not yet bound.
            }
        } else {
            releaseAllPressedButtons();
        }
    }

    @Override
    protected void onPause() {
        releaseAllPressedButtons();
        super.onPause();
    }

    @Override
    protected void onDestroy() {
        releaseAllPressedButtons();
        PENDING_PANEL_LAUNCHES.remove(slot);
        OPEN_PANELS.remove(slot, this);
        if (canvasView != null) {
            canvasView.releaseBuffers();
        }
        try {
            nativeOnPanelClosed(slot);
        } catch (UnsatisfiedLinkError ignored) {
            // Native library not yet bound.
        }
        super.onDestroy();
    }

    private void releaseAllPressedButtons() {
        if (canvasView != null) {
            canvasView.touchController.cancelActiveGesture(canvasView.touchCallbacks);
        }
        int prev = lastMouseButtons;
        if (prev != 0) {
            lastMouseButtons = 0;
            if ((prev & MotionEvent.BUTTON_PRIMARY) != 0) {
                emitButton(1, false);
            }
            if ((prev & MotionEvent.BUTTON_SECONDARY) != 0) {
                emitButton(2, false);
            }
            if ((prev & MotionEvent.BUTTON_TERTIARY) != 0) {
                emitButton(3, false);
            }
            if ((prev & MotionEvent.BUTTON_BACK) != 0) {
                emitButton(4, false);
            }
            if ((prev & MotionEvent.BUTTON_FORWARD) != 0) {
                emitButton(5, false);
            }
        }
    }

    private void dispatchMouseButtons(MotionEvent event) {
        if (canvasView != null) {
            float[] uv = canvasView.mapToRemoteNormalized(event.getX(), event.getY());
            canvasView.touchController.setTrackpadPos(uv[0], uv[1]);
            emitPointer(uv[0], uv[1]);
        }
        int buttons = event.getButtonState();
        int changed = buttons ^ lastMouseButtons;
        lastMouseButtons = buttons;
        if ((changed & MotionEvent.BUTTON_PRIMARY) != 0) {
            emitButton(1, (buttons & MotionEvent.BUTTON_PRIMARY) != 0);
        }
        if ((changed & MotionEvent.BUTTON_SECONDARY) != 0) {
            emitButton(2, (buttons & MotionEvent.BUTTON_SECONDARY) != 0);
        }
        if ((changed & MotionEvent.BUTTON_TERTIARY) != 0) {
            emitButton(3, (buttons & MotionEvent.BUTTON_TERTIARY) != 0);
        }
        if ((changed & MotionEvent.BUTTON_BACK) != 0) {
            emitButton(4, (buttons & MotionEvent.BUTTON_BACK) != 0);
        }
        if ((changed & MotionEvent.BUTTON_FORWARD) != 0) {
            emitButton(5, (buttons & MotionEvent.BUTTON_FORWARD) != 0);
        }
    }

    @Override
    public boolean onGenericMotionEvent(MotionEvent event) {
        if (event != null) {
            int action = event.getActionMasked();
            if (action == MotionEvent.ACTION_SCROLL) {
                int dy = Math.round(event.getAxisValue(MotionEvent.AXIS_VSCROLL) * 64f);
                int dx = Math.round(-event.getAxisValue(MotionEvent.AXIS_HSCROLL) * 64f);
                if (dx != 0 || dy != 0) {
                    emitWheel(dx, dy);
                    return true;
                }
            } else if ((event.getSource() & InputDevice.SOURCE_MOUSE) == InputDevice.SOURCE_MOUSE
                    && (action == MotionEvent.ACTION_BUTTON_PRESS
                            || action == MotionEvent.ACTION_BUTTON_RELEASE)) {
                dispatchMouseButtons(event);
                return true;
            } else if ((event.getSource() & InputDevice.SOURCE_JOYSTICK) == InputDevice.SOURCE_JOYSTICK
                    && action == MotionEvent.ACTION_MOVE) {
                // Quest Touch 右摇杆直接驱动独立 3D 面板页面滚动。
                float rx = event.getAxisValue(MotionEvent.AXIS_Z);
                float ry = event.getAxisValue(MotionEvent.AXIS_RZ);
                int dx = Math.abs(rx) >= 0.18f ? Math.round(-rx * 36f) : 0;
                int dy = Math.abs(ry) >= 0.18f ? Math.round(-ry * 36f) : 0;
                if (dx != 0 || dy != 0) {
                    emitWheel(dx, dy);
                    return true;
                }
            }
        }
        return super.onGenericMotionEvent(event);
    }

    @Override
    public boolean dispatchKeyEvent(KeyEvent event) {
        if (event != null) {
            int code = event.getKeyCode();
            if (code == KeyEvent.KEYCODE_BACK) {
                if (event.getAction() == KeyEvent.ACTION_UP) {
                    if (imeVisible) {
                        setSoftKeyboard(false);
                        return true;
                    }
                    if (barVisible) {
                        setBarVisible(false);
                        return true;
                    }
                } else if (imeVisible || barVisible) {
                    return true;
                }
                return super.dispatchKeyEvent(event);
            }
            if (code == KeyEvent.KEYCODE_VOLUME_UP || code == KeyEvent.KEYCODE_VOLUME_DOWN) {
                return super.dispatchKeyEvent(event);
            }
            if (!propReadOnly) {
                if (event.getAction() == KeyEvent.ACTION_MULTIPLE) {
                    @SuppressWarnings("deprecation")
                    String chars = event.getCharacters();
                    if (chars != null && !chars.isEmpty()) {
                        emitText(chars);
                        return true;
                    }
                }
                int hid = androidKeyToHid(code);
                if (hid > 0) {
                    if (event.getAction() == KeyEvent.ACTION_DOWN) {
                        emitKey(hid, true);
                        return true;
                    } else if (event.getAction() == KeyEvent.ACTION_UP) {
                        emitKey(hid, false);
                        return true;
                    }
                }
            }
        }
        return super.dispatchKeyEvent(event);
    }

    private void emitPointer(float nx, float ny) {
        if (propReadOnly) {
            return;
        }
        try {
            nativeOnPanelPointer(slot, nx, ny);
        } catch (UnsatisfiedLinkError ignored) {
            // Ignore.
        }
    }

    private void emitButton(int button, boolean pressed) {
        if (propReadOnly) {
            return;
        }
        try {
            nativeOnPanelButton(slot, button, pressed);
        } catch (UnsatisfiedLinkError ignored) {
            // Ignore.
        }
    }

    private void emitWheel(int dx, int dy) {
        if (propReadOnly) {
            return;
        }
        try {
            nativeOnPanelWheel(slot, dx, dy);
        } catch (UnsatisfiedLinkError ignored) {
            // Ignore.
        }
    }

    private void emitKey(int usage, boolean pressed) {
        if (propReadOnly) {
            return;
        }
        try {
            nativeOnPanelKey(slot, usage, pressed);
        } catch (UnsatisfiedLinkError ignored) {
            // Ignore.
        }
    }

    private void emitText(String text) {
        if (propReadOnly || text == null || text.isEmpty()) {
            return;
        }
        try {
            nativeOnPanelText(slot, text.getBytes(StandardCharsets.UTF_8));
        } catch (UnsatisfiedLinkError ignored) {
            // Ignore.
        }
    }

    private void emitProp(int kind, int delta) {
        try {
            nativeOnPanelProp(slot, kind, delta);
        } catch (UnsatisfiedLinkError ignored) {
            // Ignore.
        }
    }

    private static int androidKeyToHid(int code) {
        if (code >= KeyEvent.KEYCODE_A && code <= KeyEvent.KEYCODE_Z) {
            return 0x04 + (code - KeyEvent.KEYCODE_A);
        }
        if (code >= KeyEvent.KEYCODE_1 && code <= KeyEvent.KEYCODE_9) {
            return 0x1E + (code - KeyEvent.KEYCODE_1);
        }
        switch (code) {
            case KeyEvent.KEYCODE_0:
                return 0x27;
            case KeyEvent.KEYCODE_ENTER:
            case KeyEvent.KEYCODE_NUMPAD_ENTER:
                return 0x28;
            case KeyEvent.KEYCODE_ESCAPE:
                return 0x29;
            case KeyEvent.KEYCODE_DEL:
                return 0x2A;
            case KeyEvent.KEYCODE_TAB:
                return 0x2B;
            case KeyEvent.KEYCODE_SPACE:
                return 0x2C;
            case KeyEvent.KEYCODE_MINUS:
                return 0x2D;
            case KeyEvent.KEYCODE_EQUALS:
                return 0x2E;
            case KeyEvent.KEYCODE_LEFT_BRACKET:
                return 0x2F;
            case KeyEvent.KEYCODE_RIGHT_BRACKET:
                return 0x30;
            case KeyEvent.KEYCODE_BACKSLASH:
                return 0x31;
            case KeyEvent.KEYCODE_SEMICOLON:
                return 0x33;
            case KeyEvent.KEYCODE_APOSTROPHE:
                return 0x34;
            case KeyEvent.KEYCODE_GRAVE:
                return 0x35;
            case KeyEvent.KEYCODE_COMMA:
                return 0x36;
            case KeyEvent.KEYCODE_PERIOD:
                return 0x37;
            case KeyEvent.KEYCODE_SLASH:
                return 0x38;
            case KeyEvent.KEYCODE_CAPS_LOCK:
                return 0x39;
            case KeyEvent.KEYCODE_F1:
                return 0x3A;
            case KeyEvent.KEYCODE_F2:
                return 0x3B;
            case KeyEvent.KEYCODE_F3:
                return 0x3C;
            case KeyEvent.KEYCODE_F4:
                return 0x3D;
            case KeyEvent.KEYCODE_F5:
                return 0x3E;
            case KeyEvent.KEYCODE_F6:
                return 0x3F;
            case KeyEvent.KEYCODE_F7:
                return 0x40;
            case KeyEvent.KEYCODE_F8:
                return 0x41;
            case KeyEvent.KEYCODE_F9:
                return 0x42;
            case KeyEvent.KEYCODE_F10:
                return 0x43;
            case KeyEvent.KEYCODE_F11:
                return 0x44;
            case KeyEvent.KEYCODE_F12:
                return 0x45;
            case KeyEvent.KEYCODE_INSERT:
                return 0x49;
            case KeyEvent.KEYCODE_MOVE_HOME:
                return 0x4A;
            case KeyEvent.KEYCODE_PAGE_UP:
                return 0x4B;
            case KeyEvent.KEYCODE_FORWARD_DEL:
                return 0x4C;
            case KeyEvent.KEYCODE_MOVE_END:
                return 0x4D;
            case KeyEvent.KEYCODE_PAGE_DOWN:
                return 0x4E;
            case KeyEvent.KEYCODE_SYSRQ:
                return 0x46;
            case KeyEvent.KEYCODE_SCROLL_LOCK:
                return 0x47;
            case KeyEvent.KEYCODE_NUM_LOCK:
                return 0x53;
            case KeyEvent.KEYCODE_NUMPAD_DIVIDE:
                return 0x54;
            case KeyEvent.KEYCODE_NUMPAD_MULTIPLY:
                return 0x55;
            case KeyEvent.KEYCODE_NUMPAD_SUBTRACT:
                return 0x56;
            case KeyEvent.KEYCODE_NUMPAD_ADD:
                return 0x57;
            case KeyEvent.KEYCODE_NUMPAD_1:
                return 0x59;
            case KeyEvent.KEYCODE_NUMPAD_2:
                return 0x5A;
            case KeyEvent.KEYCODE_NUMPAD_3:
                return 0x5B;
            case KeyEvent.KEYCODE_NUMPAD_4:
                return 0x5C;
            case KeyEvent.KEYCODE_NUMPAD_5:
                return 0x5D;
            case KeyEvent.KEYCODE_NUMPAD_6:
                return 0x5E;
            case KeyEvent.KEYCODE_NUMPAD_7:
                return 0x5F;
            case KeyEvent.KEYCODE_NUMPAD_8:
                return 0x60;
            case KeyEvent.KEYCODE_NUMPAD_9:
                return 0x61;
            case KeyEvent.KEYCODE_NUMPAD_0:
                return 0x62;
            case KeyEvent.KEYCODE_NUMPAD_DOT:
                return 0x63;
            case KeyEvent.KEYCODE_DPAD_RIGHT:
                return 0x4F;
            case KeyEvent.KEYCODE_DPAD_LEFT:
                return 0x50;
            case KeyEvent.KEYCODE_DPAD_DOWN:
                return 0x51;
            case KeyEvent.KEYCODE_DPAD_UP:
                return 0x52;
            case KeyEvent.KEYCODE_CTRL_LEFT:
                return 0xE0;
            case KeyEvent.KEYCODE_SHIFT_LEFT:
                return 0xE1;
            case KeyEvent.KEYCODE_ALT_LEFT:
                return 0xE2;
            case KeyEvent.KEYCODE_META_LEFT:
                return 0xE3;
            case KeyEvent.KEYCODE_CTRL_RIGHT:
                return 0xE4;
            case KeyEvent.KEYCODE_SHIFT_RIGHT:
                return 0xE5;
            case KeyEvent.KEYCODE_ALT_RIGHT:
                return 0xE6;
            case KeyEvent.KEYCODE_META_RIGHT:
                return 0xE7;
            default:
                return 0;
        }
    }

    private final class PanelCanvasView extends View {
        // Triple-buffered bitmap handoff: writer converts BGRA->ARGB and uploads into writeBitmap
        // under writeLock with ZERO contention against UI onDraw; frameLock is only held for the
        // 3-reference swap (microseconds instead of 15-30ms).
        private final Object writeLock = new Object();
        private final Object frameLock = new Object();
        private Bitmap frontBitmap;
        private Bitmap readyBitmap;
        private Bitmap writeBitmap;
        private boolean readyFresh = false;
        private volatile boolean buffersReleased = false;
        private int[] argbScratch;
        private int canonicalW = 0;
        private int canonicalH = 0;
        private int[] prevRects1 = null;
        private int[] prevRects2 = null;
        private final Paint paint = new Paint(Paint.FILTER_BITMAP_FLAG | Paint.ANTI_ALIAS_FLAG);
        private final Paint vignettePaint = new Paint();
        private final Matrix drawMatrix = new Matrix();
        private final RectF dstRect = new RectF();

        private final PanelTouchController touchController = new PanelTouchController();
        private final PanelTouchController.Callbacks touchCallbacks =
                new PanelTouchController.Callbacks() {
                    @Override
                    public float[] mapToRemoteNormalized(float x, float y) {
                        return PanelCanvasView.this.mapToRemoteNormalized(x, y);
                    }

                    @Override
                    public void emitPointer(float nx, float ny) {
                        RustFlowsPanelActivity.this.emitPointer(nx, ny);
                    }

                    @Override
                    public void emitButton(int button, boolean pressed) {
                        RustFlowsPanelActivity.this.emitButton(button, pressed);
                    }

                    @Override
                    public void emitWheel(int dx, int dy) {
                        RustFlowsPanelActivity.this.emitWheel(dx, dy);
                    }
                };

        PanelCanvasView(Context ctx) {
            super(ctx);
            rebuildColorFilter();
        }

        void rebuildColorFilter() {
            ColorMatrix cm = new ColorMatrix();
            float sat = Math.max(0.5f, Math.min(1.5f, propSaturation / 100f));
            cm.setSaturation(sat);

            float con = Math.max(0.7f, Math.min(1.4f, propContrast / 100f));
            float br = Math.max(-0.4f, Math.min(0.4f, propBrightness / 100f)) * 255f;
            float t = Math.max(-1f, Math.min(1f, propColorTemp / 100f));
            float rGain = 1f + Math.max(0f, -t) * 0.14f - Math.max(0f, t) * 0.08f;
            float gGain = 1f - Math.abs(t) * 0.03f;
            float bGain = 1f + Math.max(0f, t) * 0.14f - Math.max(0f, -t) * 0.24f;
            float off = (1f - con) * 127.5f + br;
            ColorMatrix grade = new ColorMatrix(new float[]{
                    con * rGain, 0, 0, 0, off,
                    0, con * gGain, 0, 0, off,
                    0, 0, con * bGain, 0, off,
                    0, 0, 0, 1, 0,
            });
            cm.postConcat(grade);
            paint.setColorFilter(new ColorMatrixColorFilter(cm));
        }

        private Bitmap ensureWriteBitmap(int w, int h) {
            if (writeBitmap == null
                    || writeBitmap.isRecycled()
                    || writeBitmap.getWidth() != w
                    || writeBitmap.getHeight() != h) {
                if (writeBitmap != null && !writeBitmap.isRecycled()) {
                    writeBitmap.recycle();
                }
                writeBitmap = Bitmap.createBitmap(w, h, Bitmap.Config.ARGB_8888);
            }
            return writeBitmap;
        }

        private boolean publishWriteBitmap(int w, int h) {
            synchronized (frameLock) {
                if (buffersReleased) {
                    return false;
                }
                Bitmap oldReady = readyBitmap;
                readyBitmap = writeBitmap;
                writeBitmap = oldReady;
                readyFresh = true;
            }
            if (writeBitmap != null
                    && !writeBitmap.isRecycled()
                    && (writeBitmap.getWidth() != w || writeBitmap.getHeight() != h)) {
                writeBitmap.recycle();
                writeBitmap = null;
            }
            postInvalidateOnAnimation();
            return true;
        }

        void releaseBuffers() {
            Bitmap oldReady;
            Bitmap oldFront;
            synchronized (frameLock) {
                buffersReleased = true;
                readyFresh = false;
                oldReady = readyBitmap;
                readyBitmap = null;
                oldFront = frontBitmap;
                frontBitmap = null;
            }
            if (oldReady != null && !oldReady.isRecycled()) {
                oldReady.recycle();
            }
            if (oldFront != null && !oldFront.isRecycled()) {
                oldFront.recycle();
            }
            synchronized (writeLock) {
                if (writeBitmap != null && !writeBitmap.isRecycled()) {
                    writeBitmap.recycle();
                }
                writeBitmap = null;
                argbScratch = null;
            }
        }

        boolean updateFrameDirect(int w, int h, ByteBuffer bgra) {
            if (buffersReleased || w <= 0 || h <= 0 || bgra == null) {
                return false;
            }
            long pixelsLong = (long) w * (long) h;
            if (pixelsLong <= 0 || pixelsLong > Integer.MAX_VALUE / 4) {
                return false;
            }
            int pixels = (int) pixelsLong;
            if (bgra.capacity() < pixels * 4) {
                return false;
            }
            synchronized (writeLock) {
                if (buffersReleased) {
                    return false;
                }
                if (argbScratch == null || argbScratch.length < pixels) {
                    argbScratch = new int[pixels];
                }
                if (!PanelFrameConverter.bgraBufferToArgb(w, h, bgra, argbScratch)) {
                    return false;
                }
                canonicalW = w;
                canonicalH = h;
                prevRects1 = new int[] {0, 0, w, h};
                prevRects2 = prevRects1;
                Bitmap dst = ensureWriteBitmap(w, h);
                dst.setPixels(argbScratch, 0, w, 0, 0, w, h);
                return publishWriteBitmap(w, h);
            }
        }

        private void uploadPackedRects(Bitmap dst, int w, int h, int[] rects) {
            if (rects == null) {
                return;
            }
            for (int i = 0; i + 3 < rects.length; i += 4) {
                int rx = rects[i];
                int ry = rects[i + 1];
                int rw = rects[i + 2];
                int rh = rects[i + 3];
                if (rx >= 0 && ry >= 0 && rw > 0 && rh > 0 && rx + rw <= w && ry + rh <= h) {
                    dst.setPixels(argbScratch, ry * w + rx, w, rx, ry, rw, rh);
                }
            }
        }

        boolean updateFrameRectsDirect(int w, int h, ByteBuffer bgra, int[] rects) {
            if (buffersReleased || w <= 0 || h <= 0 || bgra == null) {
                return false;
            }
            if (rects == null || rects.length < 4 || (rects.length & 3) != 0) {
                return updateFrameDirect(w, h, bgra);
            }
            long fullArea = (long) w * (long) h;
            long dirtyArea = 0L;
            for (int i = 0; i + 3 < rects.length; i += 4) {
                dirtyArea += (long) Math.max(0, rects[i + 2]) * (long) Math.max(0, rects[i + 3]);
            }
            // If canonical buffer isn't initialized for this size or dirty area > 50%, do full frame.
            synchronized (writeLock) {
                if (buffersReleased) {
                    return false;
                }
                boolean sizeChanged = canonicalW != w || canonicalH != h || argbScratch == null;
                boolean writeNew =
                        writeBitmap == null
                                || writeBitmap.isRecycled()
                                || writeBitmap.getWidth() != w
                                || writeBitmap.getHeight() != h;
                if (sizeChanged || dirtyArea * 2L > fullArea) {
                    return updateFrameDirect(w, h, bgra);
                }
                for (int i = 0; i + 3 < rects.length; i += 4) {
                    if (!PanelFrameConverter.bgraBufferRectToArgb(
                            w, h, bgra, rects[i], rects[i + 1], rects[i + 2], rects[i + 3], argbScratch)) {
                        return false;
                    }
                }
                Bitmap dst = ensureWriteBitmap(w, h);
                if (writeNew) {
                    dst.setPixels(argbScratch, 0, w, 0, 0, w, h);
                } else {
                    // Triple buffer may lag canonical argbScratch by at most 2 frames' dirty rects.
                    uploadPackedRects(dst, w, h, prevRects2);
                    uploadPackedRects(dst, w, h, prevRects1);
                    uploadPackedRects(dst, w, h, rects);
                }
                prevRects2 = prevRects1;
                prevRects1 = rects.clone();
                return publishWriteBitmap(w, h);
            }
        }

        boolean updateFrame(int w, int h, byte[] bgra) {
            if (buffersReleased || w <= 0 || h <= 0 || bgra == null) {
                return false;
            }
            long pixelsLong = (long) w * (long) h;
            if (pixelsLong <= 0 || pixelsLong > Integer.MAX_VALUE / 4) {
                return false;
            }
            int pixels = (int) pixelsLong;
            if (bgra.length < pixels * 4) {
                return false;
            }
            synchronized (writeLock) {
                if (buffersReleased) {
                    return false;
                }
                if (argbScratch == null || argbScratch.length < pixels) {
                    argbScratch = new int[pixels];
                }
                if (!PanelFrameConverter.bgraBytesToArgb(w, h, bgra, argbScratch)) {
                    return false;
                }
                canonicalW = w;
                canonicalH = h;
                prevRects1 = new int[] {0, 0, w, h};
                prevRects2 = prevRects1;
                Bitmap dst = ensureWriteBitmap(w, h);
                dst.setPixels(argbScratch, 0, w, 0, 0, w, h);
                return publishWriteBitmap(w, h);
            }
        }

        @Override
        protected void onDraw(Canvas canvas) {
            canvas.drawColor(Color.BLACK);
            int vw = getWidth();
            int vh = getHeight();
            if (vw <= 0 || vh <= 0 || buffersReleased) {
                return;
            }
            Bitmap bmp;
            synchronized (frameLock) {
                if (buffersReleased) {
                    return;
                }
                if (readyFresh && readyBitmap != null && !readyBitmap.isRecycled()) {
                    Bitmap prevFront = frontBitmap;
                    frontBitmap = readyBitmap;
                    readyBitmap = prevFront;
                    readyFresh = false;
                }
                bmp = frontBitmap;
            }
            if (bmp == null || bmp.isRecycled()) {
                return;
            }
            int bw = bmp.getWidth();
            int bh = bmp.getHeight();
            int rot = ((propRotation % 360) + 360) % 360;
            boolean swap = rot == 90 || rot == 270;
            float effW = swap ? bh : bw;
            float effH = swap ? bw : bh;
            float scaleX = vw / effW;
            float scaleY = vh / effH;
            float baseScale = propFill ? Math.max(scaleX, scaleY) : Math.min(scaleX, scaleY);
            float zoom = Math.max(1.0f, Math.min(2.5f, propZoomPct / 100f));
            float scale = baseScale * zoom;
            float panX = (propPanXMilli / 1000f) * vw;
            float panY = (propPanYMilli / 1000f) * vh;

            drawMatrix.reset();
            drawMatrix.postTranslate(-bw * 0.5f, -bh * 0.5f);
            if (rot != 0) {
                drawMatrix.postRotate(rot);
            }
            drawMatrix.postScale(scale, scale);
            drawMatrix.postTranslate(vw * 0.5f - panX, vh * 0.5f - panY);
            canvas.drawBitmap(bmp, drawMatrix, paint);

            float drawnW = effW * scale;
            float drawnH = effH * scale;
            dstRect.set(
                    vw * 0.5f - drawnW * 0.5f - panX,
                    vh * 0.5f - drawnH * 0.5f - panY,
                    vw * 0.5f + drawnW * 0.5f - panX,
                    vh * 0.5f + drawnH * 0.5f - panY);
            if (propCurvature > 0) {
                float strength = Math.min(1f, propCurvature / 100f) * 0.42f;
                int edgeAlpha = Math.round(strength * 255f);
                RadialGradient grad = new RadialGradient(
                        vw * 0.5f,
                        vh * 0.5f,
                        Math.max(vw, vh) * 0.72f,
                        new int[]{0x00000000, 0x00000000, (edgeAlpha << 24)},
                        new float[]{0f, 0.72f, 1f},
                        Shader.TileMode.CLAMP);
                vignettePaint.setShader(grad);
                canvas.drawRect(0, 0, vw, vh, vignettePaint);
            }
        }

        private float[] mapToRemoteNormalized(float x, float y) {
            float w = Math.max(1f, dstRect.width());
            float h = Math.max(1f, dstRect.height());
            float u = Math.max(0f, Math.min(1f, (x - dstRect.left) / w));
            float v = Math.max(0f, Math.min(1f, (y - dstRect.top) / h));
            int rot = ((propRotation % 360) + 360) % 360;
            switch (rot) {
                case 90:
                    return new float[]{v, 1f - u};
                case 180:
                    return new float[]{1f - u, 1f - v};
                case 270:
                    return new float[]{1f - v, u};
                default:
                    return new float[]{u, v};
            }
        }

        @Override
        public boolean onHoverEvent(MotionEvent event) {
            if (event != null) {
                boolean isMouse =
                        (event.getSource() & InputDevice.SOURCE_MOUSE) == InputDevice.SOURCE_MOUSE;
                if (isMouse || !propTrackpad) {
                    float[] uv = mapToRemoteNormalized(event.getX(), event.getY());
                    touchController.setTrackpadPos(uv[0], uv[1]);
                    emitPointer(uv[0], uv[1]);
                    return true;
                }
            }
            return super.onHoverEvent(event);
        }

        @Override
        public boolean onTouchEvent(MotionEvent event) {
            if (event == null) {
                return false;
            }
            if ((event.getSource() & InputDevice.SOURCE_MOUSE) == InputDevice.SOURCE_MOUSE) {
                dispatchMouseButtons(event);
                return true;
            }

            int action = event.getActionMasked();
            float x0 = event.getPointerCount() > 0 ? event.getX(0) : event.getX();
            float y0 = event.getPointerCount() > 0 ? event.getY(0) : event.getY();
            return touchController.onTouch(
                    action,
                    event.getPointerCount(),
                    x0,
                    y0,
                    SystemClock.uptimeMillis(),
                    getWidth(),
                    getHeight(),
                    dp(16),
                    dp(6),
                    propTrackpad,
                    touchCallbacks);
        }
    }

    private final class PanelImeView extends View {
        PanelImeView(Context ctx) {
            super(ctx);
            setFocusable(true);
            setFocusableInTouchMode(true);
            setClickable(false);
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
            return new BaseInputConnection(this, false) {
                private String composing = "";

                private void flushComposing() {
                    if (!composing.isEmpty()) {
                        String pending = composing;
                        composing = "";
                        emitText(pending);
                    }
                }

                @Override
                public boolean setComposingText(CharSequence text, int newCursorPosition) {
                    composing = text != null ? text.toString() : "";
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
                        emitText(text.toString());
                    }
                    return true;
                }

                @Override
                public boolean deleteSurroundingText(int beforeLength, int afterLength) {
                    composing = "";
                    for (int i = 0; i < Math.min(beforeLength, 16); i++) {
                        emitKey(0x2A, true);
                        emitKey(0x2A, false);
                    }
                    for (int i = 0; i < Math.min(afterLength, 16); i++) {
                        emitKey(0x4C, true);
                        emitKey(0x4C, false);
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
                    emitKey(0x28, true);
                    emitKey(0x28, false);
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
                            || code == KeyEvent.KEYCODE_VOLUME_DOWN) {
                        return super.sendKeyEvent(event);
                    }
                    if (event.getAction() == KeyEvent.ACTION_MULTIPLE) {
                        @SuppressWarnings("deprecation")
                        String chars = event.getCharacters();
                        if (chars != null && !chars.isEmpty()) {
                            composing = "";
                            emitText(chars);
                            return true;
                        }
                    }
                    if (event.getAction() != KeyEvent.ACTION_DOWN) {
                        return true;
                    }
                    if (code == KeyEvent.KEYCODE_DEL) {
                        if (!composing.isEmpty()) {
                            composing = composing.substring(0, composing.length() - 1);
                        } else {
                            emitKey(0x2A, true);
                            emitKey(0x2A, false);
                        }
                        return true;
                    }
                    int hid = androidKeyToHid(code);
                    if (hid > 0 && !event.isShiftPressed() && !event.isAltPressed() && !event.isCtrlPressed()) {
                        flushComposing();
                        emitKey(hid, true);
                        emitKey(hid, false);
                        return true;
                    }
                    int uni = event.getUnicodeChar();
                    if (uni > 0 && !Character.isISOControl(uni)) {
                        flushComposing();
                        emitText(new String(Character.toChars(uni)));
                        return true;
                    }
                    return false;
                }
            };
        }
    }
}
