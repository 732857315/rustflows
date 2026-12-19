package dev.rustflows;

import android.app.NativeActivity;
import android.content.ClipboardManager;
import android.content.Context;
import android.content.Intent;
import android.content.res.Configuration;
import android.graphics.Rect;
import android.media.projection.MediaProjectionManager;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.provider.Settings;
import android.text.InputType;
import android.util.DisplayMetrics;
import android.view.Display;
import android.view.KeyEvent;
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

import java.io.File;
import java.io.IOException;
import java.lang.ref.WeakReference;
import java.nio.charset.StandardCharsets;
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
    private static volatile boolean windowFocused = false;
    private static volatile boolean imeRequested = false;
    private static final AtomicInteger clipboardGen = new AtomicInteger(1);

    private ImeBridgeView imeBridge;
    private ClipboardManager clipboardManager;
    private final ClipboardManager.OnPrimaryClipChangedListener clipListener =
            clipboardGen::incrementAndGet;

    private static native void nativeOnImeCommit(byte[] utf8);

    private static native void nativeOnImeKey(int keyCode, int count);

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
    }

    @Override
    protected void onPause() {
        windowFocused = false;
        super.onPause();
    }

    @Override
    public void onWindowFocusChanged(boolean hasFocus) {
        super.onWindowFocusChanged(hasFocus);
        windowFocused = hasFocus;
        if (hasFocus) {
            // Re-sync clipboard once upon returning to RustFlows (e.g. after copying token in Browser).
            clipboardGen.incrementAndGet();
            if (imeRequested) {
                applySoftKeyboard(true);
            }
        }
    }

    @Override
    public void onConfigurationChanged(Configuration newConfig) {
        super.onConfigurationChanged(newConfig);
        refreshDisplayMetrics();
    }

    @Override
    protected void onDestroy() {
        windowFocused = false;
        imeRequested = false;
        unregisterClipboardListener();
        if (current.get() == this) {
            current = new WeakReference<>(null);
        }
        super.onDestroy();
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
                Intent intent = mpm.createScreenCaptureIntent();
                act.startActivityForResult(intent, REQ_MEDIA_PROJECTION);
            } catch (RuntimeException ignored) {
                // Ignore if the system cannot display the MediaProjection prompt.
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
     * Opens the system Accessibility Settings screen so the user can enable the gesture service.
     */
    public static boolean openAccessibilitySettings() {
        RustFlowsActivity act = current.get();
        if (act == null) {
            return false;
        }
        Intent intent = new Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS);
        intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
        try {
            act.startActivity(intent);
            return true;
        } catch (RuntimeException e) {
            return false;
        }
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

    @Override
    @SuppressWarnings("deprecation")
    protected void onActivityResult(int requestCode, int resultCode, Intent data) {
        super.onActivityResult(requestCode, resultCode, data);
        if (requestCode == REQ_MEDIA_PROJECTION && resultCode == RESULT_OK && data != null) {
            Intent svc = new Intent(this, RustFlowsCaptureService.class);
            svc.putExtra(RustFlowsCaptureService.EXTRA_RESULT_CODE, resultCode);
            svc.putExtra(RustFlowsCaptureService.EXTRA_DATA, data);
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                startForegroundService(svc);
            } else {
                startService(svc);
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
