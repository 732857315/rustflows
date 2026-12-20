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
import android.view.WindowManager;
import android.view.inputmethod.BaseInputConnection;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputConnection;
import android.view.inputmethod.InputMethodManager;
import android.widget.FrameLayout;
import android.widget.LinearLayout;
import android.widget.TextView;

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

    private static final ConcurrentHashMap<Integer, RustFlowsPanelActivity> OPEN_PANELS =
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
        host.runOnUiThread(() -> {
            if (!host.isFinishing()) {
                try {
                    host.startActivity(intent);
                } catch (RuntimeException ignored) {
                    // Multi-window launch not permitted on this device.
                }
            }
        });
        return true;
    }

    public static void closePanel(int slot) {
        RustFlowsPanelActivity act = OPEN_PANELS.remove(slot);
        if (act != null && !act.isFinishing()) {
            act.runOnUiThread(act::finish);
        }
    }

    public static void closeAllPanels() {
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
        return act != null && !act.isFinishing() && !act.isDestroyed();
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
            if (act.canvasView != null) {
                act.canvasView.rebuildColorFilter();
                act.canvasView.invalidate();
            }
        });
    }

    public static void pushPanelFrame(int slot, int width, int height, byte[] bgra) {
        RustFlowsPanelActivity act = OPEN_PANELS.get(slot);
        if (act == null || act.isFinishing() || act.canvasView == null) {
            return;
        }
        act.canvasView.updateFrame(width, height, bgra);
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

        bar.addView(buildButton("亮-", 0xFF1E293B, v -> emitProp(PROP_BRIGHTNESS, -10)));
        bar.addView(buildButton("亮+", 0xFF1E293B, v -> emitProp(PROP_BRIGHTNESS, 10)));
        bar.addView(buildButton("护眼", 0xFF1E293B, v -> emitProp(PROP_CYCLE_COLOR_TEMP, 1)));
        bar.addView(buildButton("缩放", 0xFF1E293B, v -> emitProp(PROP_ZOOM, 1)));
        bar.addView(buildButton("旋转", 0xFF1E293B, v -> emitProp(PROP_ROTATE, 1)));
        bar.addView(buildButton("填满", 0xFF1E293B, v -> emitProp(PROP_TOGGLE_FIT_FILL, 1)));
        bar.addView(buildButton("触控", 0xFF1E293B, v -> emitProp(PROP_TOGGLE_TRACKPAD, 1)));
        bar.addView(buildButton("右键", 0xFF1E293B, v -> {
            emitButton(2, true);
            emitButton(2, false);
        }));
        bar.addView(buildButton("键盘", 0xFF2563EB, v -> toggleSoftKeyboard()));
        bar.addView(buildButton("收起栏", 0xFF1E293B, v -> setBarVisible(false)));
        bar.addView(buildButton("收回", 0xFF991B1B, v -> finish()));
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

    private void toggleSoftKeyboard() {
        imeVisible = !imeVisible;
        InputMethodManager imm = (InputMethodManager) getSystemService(Context.INPUT_METHOD_SERVICE);
        if (imm == null || imeView == null) {
            return;
        }
        if (imeVisible) {
            imeView.requestFocus();
            imm.showSoftInput(imeView, InputMethodManager.SHOW_IMPLICIT);
        } else {
            imm.hideSoftInputFromWindow(imeView.getWindowToken(), 0);
        }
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
        }
    }

    @Override
    protected void onDestroy() {
        OPEN_PANELS.remove(slot, this);
        try {
            nativeOnPanelClosed(slot);
        } catch (UnsatisfiedLinkError ignored) {
            // Native library not yet bound.
        }
        super.onDestroy();
    }

    @Override
    public boolean onGenericMotionEvent(MotionEvent event) {
        if (event != null && event.getActionMasked() == MotionEvent.ACTION_SCROLL) {
            int dy = Math.round(event.getAxisValue(MotionEvent.AXIS_VSCROLL) * 64f);
            int dx = Math.round(-event.getAxisValue(MotionEvent.AXIS_HSCROLL) * 64f);
            if (dx != 0 || dy != 0) {
                emitWheel(dx, dy);
                return true;
            }
        }
        return super.onGenericMotionEvent(event);
    }

    @Override
    public boolean dispatchKeyEvent(KeyEvent event) {
        if (event != null && !propReadOnly) {
            int code = event.getKeyCode();
            if (code == KeyEvent.KEYCODE_BACK
                    || code == KeyEvent.KEYCODE_VOLUME_UP
                    || code == KeyEvent.KEYCODE_VOLUME_DOWN) {
                return super.dispatchKeyEvent(event);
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
            case KeyEvent.KEYCODE_FORWARD_DEL:
                return 0x4C;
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
        private final Object frameLock = new Object();
        private Bitmap bitmap;
        private int[] argbScratch;
        private final Paint paint = new Paint(Paint.FILTER_BITMAP_FLAG | Paint.ANTI_ALIAS_FLAG);
        private final Paint vignettePaint = new Paint();
        private final Matrix drawMatrix = new Matrix();
        private final RectF dstRect = new RectF();

        private float downX;
        private float downY;
        private float lastX;
        private float lastY;
        private long downAt;
        private boolean dragging;
        private boolean twoFinger;
        private float trackpadX = 0.5f;
        private float trackpadY = 0.5f;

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

        void updateFrame(int w, int h, byte[] bgra) {
            if (w <= 0 || h <= 0 || bgra == null || bgra.length < w * h * 4) {
                return;
            }
            int pixels = w * h;
            synchronized (frameLock) {
                if (argbScratch == null || argbScratch.length < pixels) {
                    argbScratch = new int[pixels];
                }
                for (int i = 0, p = 0; i < pixels; i++, p += 4) {
                    int b = bgra[p] & 0xFF;
                    int g = bgra[p + 1] & 0xFF;
                    int r = bgra[p + 2] & 0xFF;
                    argbScratch[i] = 0xFF000000 | (r << 16) | (g << 8) | b;
                }
                if (bitmap == null || bitmap.getWidth() != w || bitmap.getHeight() != h) {
                    if (bitmap != null) {
                        bitmap.recycle();
                    }
                    bitmap = Bitmap.createBitmap(w, h, Bitmap.Config.ARGB_8888);
                }
                bitmap.setPixels(argbScratch, 0, w, 0, 0, w, h);
            }
            postInvalidateOnAnimation();
        }

        @Override
        protected void onDraw(Canvas canvas) {
            canvas.drawColor(Color.BLACK);
            int vw = getWidth();
            int vh = getHeight();
            if (vw <= 0 || vh <= 0) {
                return;
            }
            synchronized (frameLock) {
                if (bitmap == null || bitmap.isRecycled()) {
                    return;
                }
                int bw = bitmap.getWidth();
                int bh = bitmap.getHeight();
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
                canvas.drawBitmap(bitmap, drawMatrix, paint);

                float drawnW = effW * scale;
                float drawnH = effH * scale;
                dstRect.set(
                        vw * 0.5f - drawnW * 0.5f - panX,
                        vh * 0.5f - drawnH * 0.5f - panY,
                        vw * 0.5f + drawnW * 0.5f - panX,
                        vh * 0.5f + drawnH * 0.5f - panY);
            }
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
            if (event != null && !propTrackpad) {
                float[] uv = mapToRemoteNormalized(event.getX(), event.getY());
                trackpadX = uv[0];
                trackpadY = uv[1];
                emitPointer(uv[0], uv[1]);
                return true;
            }
            return super.onHoverEvent(event);
        }

        @Override
        public boolean onTouchEvent(MotionEvent event) {
            if (event == null) {
                return false;
            }
            if ((event.getSource() & InputDevice.SOURCE_MOUSE) == InputDevice.SOURCE_MOUSE) {
                float[] uv = mapToRemoteNormalized(event.getX(), event.getY());
                emitPointer(uv[0], uv[1]);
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
                return true;
            }

            int action = event.getActionMasked();
            float slop = dp(16);
            switch (action) {
                case MotionEvent.ACTION_DOWN:
                    downX = lastX = event.getX();
                    downY = lastY = event.getY();
                    downAt = SystemClock.uptimeMillis();
                    dragging = false;
                    twoFinger = false;
                    if (!propTrackpad) {
                        float[] uv = mapToRemoteNormalized(downX, downY);
                        trackpadX = uv[0];
                        trackpadY = uv[1];
                        emitPointer(uv[0], uv[1]);
                    }
                    return true;
                case MotionEvent.ACTION_POINTER_DOWN:
                    if (dragging) {
                        emitButton(1, false);
                        dragging = false;
                    }
                    twoFinger = true;
                    lastX = event.getX(0);
                    lastY = event.getY(0);
                    return true;
                case MotionEvent.ACTION_MOVE: {
                    float cx = event.getX(0);
                    float cy = event.getY(0);
                    float dx = cx - lastX;
                    float dy = cy - lastY;
                    lastX = cx;
                    lastY = cy;
                    if (twoFinger) {
                        if (Math.abs(dx) >= 1f || Math.abs(dy) >= 1f) {
                            emitWheel(Math.round(dx), Math.round(dy));
                        }
                        return true;
                    }
                    float dist = Math.max(Math.abs(cx - downX), Math.abs(cy - downY));
                    if (propTrackpad) {
                        if (dist > slop) {
                            dragging = true;
                        }
                        if (dragging) {
                            trackpadX = Math.max(0f, Math.min(1f, trackpadX + dx / Math.max(1f, getWidth()) * 1.35f));
                            trackpadY = Math.max(0f, Math.min(1f, trackpadY + dy / Math.max(1f, getHeight()) * 1.35f));
                            emitPointer(trackpadX, trackpadY);
                        }
                    } else {
                        if (!dragging && dist > slop) {
                            dragging = true;
                            emitButton(1, true);
                        }
                        if (dragging) {
                            float[] uv = mapToRemoteNormalized(cx, cy);
                            trackpadX = uv[0];
                            trackpadY = uv[1];
                            emitPointer(uv[0], uv[1]);
                        }
                    }
                    return true;
                }
                case MotionEvent.ACTION_UP:
                case MotionEvent.ACTION_CANCEL:
                    if (twoFinger) {
                        if (action == MotionEvent.ACTION_UP
                                && SystemClock.uptimeMillis() - downAt <= 320L) {
                            emitButton(2, true);
                            emitButton(2, false);
                        }
                        twoFinger = false;
                        return true;
                    }
                    if (!propTrackpad && dragging) {
                        emitButton(1, false);
                    } else if (action == MotionEvent.ACTION_UP && !dragging) {
                        long held = SystemClock.uptimeMillis() - downAt;
                        int btn = held >= 450L ? 2 : 1;
                        if (propTrackpad) {
                            emitPointer(trackpadX, trackpadY);
                        } else {
                            float[] uv = mapToRemoteNormalized(event.getX(), event.getY());
                            emitPointer(uv[0], uv[1]);
                        }
                        emitButton(btn, true);
                        emitButton(btn, false);
                    }
                    dragging = false;
                    return true;
                default:
                    return true;
            }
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
                @Override
                public boolean commitText(CharSequence text, int newCursorPosition) {
                    if (text != null && text.length() > 0) {
                        emitText(text.toString());
                    }
                    return true;
                }

                @Override
                public boolean deleteSurroundingText(int beforeLength, int afterLength) {
                    for (int i = 0; i < Math.min(beforeLength, 16); i++) {
                        emitKey(0x2A, true);
                        emitKey(0x2A, false);
                    }
                    return true;
                }

                @Override
                public boolean performEditorAction(int editorAction) {
                    emitKey(0x28, true);
                    emitKey(0x28, false);
                    return true;
                }
            };
        }
    }
}
