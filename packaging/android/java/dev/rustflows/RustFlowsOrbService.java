package dev.rustflows;

import android.animation.ValueAnimator;
import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.Context;
import android.content.Intent;
import android.content.pm.ServiceInfo;
import android.graphics.Canvas;
import android.graphics.Color;
import android.graphics.Paint;
import android.graphics.PixelFormat;
import android.graphics.RectF;
import android.graphics.drawable.Drawable;
import android.os.Build;
import android.os.Handler;
import android.os.IBinder;
import android.os.Looper;
import android.provider.Settings;
import android.util.DisplayMetrics;
import android.view.Gravity;
import android.view.MotionEvent;
import android.view.View;
import android.view.WindowManager;
import android.view.animation.DecelerateInterpolator;

/**
 * Android / Meta Quest system-wide floating quick-access orb & background standby service.
 *
 * <p>Provides a draggable circular orb that snaps smoothly to the left/right screen edge,
 * auto-tucks half-hidden after idle when enabled, and brings {@link RustFlowsActivity} back
 * to the foreground with a single tap while keeping LAN Reverse-Dock & sharing alive.
 */
public class RustFlowsOrbService extends Service {
    public static final String ACTION_START = "dev.rustflows.action.ORB_START";
    public static final String ACTION_STOP = "dev.rustflows.action.ORB_STOP";
    public static final String EXTRA_AUTO_HIDE = "auto_hide";

    private static final String CHANNEL_ID = "rustflows_standby";
    private static final int NOTIFICATION_ID = 1002;
    private static final int ORB_DP = 52;
    private static final long AUTO_HIDE_DELAY_MS = 2200L;

    private WindowManager windowManager;
    private WindowManager.LayoutParams params;
    private OrbView orbView;
    private Handler handler;
    private ValueAnimator snapAnimator;

    private boolean autoHide = true;
    private boolean snappedRight = true;
    private boolean tucked = false;
    private int orbPx = 120;

    private final Runnable tuckRunnable = new Runnable() {
        @Override
        public void run() {
            if (autoHide && !tucked && orbView != null) {
                setTucked(true, true);
            }
        }
    };

    public static void startOrUpdate(Context ctx, boolean autoHide) {
        if (ctx == null) {
            return;
        }
        Intent intent = new Intent(ctx, RustFlowsOrbService.class);
        intent.setAction(ACTION_START);
        intent.putExtra(EXTRA_AUTO_HIDE, autoHide);
        try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                ctx.startForegroundService(intent);
            } else {
                ctx.startService(intent);
            }
        } catch (RuntimeException ignored) {
            // Best-effort: restricted OEM background launch may refuse until user opens app.
        }
    }

    public static void stopOrb(Context ctx) {
        if (ctx == null) {
            return;
        }
        try {
            ctx.stopService(new Intent(ctx, RustFlowsOrbService.class));
        } catch (RuntimeException ignored) {
        }
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }

    @Override
    public void onCreate() {
        super.onCreate();
        handler = new Handler(Looper.getMainLooper());
        windowManager = (WindowManager) getSystemService(WINDOW_SERVICE);
        float density = getResources().getDisplayMetrics().density;
        orbPx = Math.max(88, Math.round(ORB_DP * density));
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        if (intent != null && ACTION_STOP.equals(intent.getAction())) {
            removeOrbView();
            stopSelf();
            return START_NOT_STICKY;
        }
        if (intent != null && intent.hasExtra(EXTRA_AUTO_HIDE)) {
            autoHide = intent.getBooleanExtra(EXTRA_AUTO_HIDE, true);
        }

        try {
            startForegroundCompat();
        } catch (RuntimeException e) {
            stopSelf();
            return START_NOT_STICKY;
        }

        if (canDrawOverlay()) {
            ensureOrbView();
            if (!autoHide && tucked) {
                setTucked(false, true);
            } else if (autoHide) {
                scheduleTuck();
            }
        } else {
            removeOrbView();
        }
        return START_STICKY;
    }

    @Override
    public void onDestroy() {
        cancelTimers();
        removeOrbView();
        super.onDestroy();
    }

    private boolean canDrawOverlay() {
        return Build.VERSION.SDK_INT < Build.VERSION_CODES.M || Settings.canDrawOverlays(this);
    }

    private void startForegroundCompat() {
        NotificationManager nm = (NotificationManager) getSystemService(NOTIFICATION_SERVICE);
        if (nm != null && Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            NotificationChannel ch = new NotificationChannel(
                    CHANNEL_ID,
                    "RustFlows 后台常驻与悬浮球",
                    NotificationManager.IMPORTANCE_LOW);
            ch.setDescription("保持设备局域网反向驻留在线与快捷悬浮球响应");
            ch.setShowBadge(false);
            nm.createNotificationChannel(ch);
        }

        Intent openIntent = new Intent(this, RustFlowsActivity.class);
        openIntent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK | Intent.FLAG_ACTIVITY_REORDER_TO_FRONT | Intent.FLAG_ACTIVITY_SINGLE_TOP);
        int piFlags = PendingIntent.FLAG_UPDATE_CURRENT;
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) {
            piFlags |= PendingIntent.FLAG_IMMUTABLE;
        }
        PendingIntent pi = PendingIntent.getActivity(this, 102, openIntent, piFlags);

        Notification.Builder builder = Build.VERSION.SDK_INT >= Build.VERSION_CODES.O
                ? new Notification.Builder(this, CHANNEL_ID)
                : new Notification.Builder(this);
        Notification notification = builder
                .setContentTitle("RustFlows 正在后台运行")
                .setContentText("设备保持在线可随时连接，轻点打开主界面")
                .setSmallIcon(getApplicationInfo().icon)
                .setOngoing(true)
                .setContentIntent(pi)
                .build();

        if (Build.VERSION.SDK_INT >= 34) {
            startForeground(NOTIFICATION_ID, notification, ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE);
        } else {
            startForeground(NOTIFICATION_ID, notification);
        }
    }

    private DisplayMetrics displayMetrics() {
        return getResources().getDisplayMetrics();
    }

    private void ensureOrbView() {
        if (orbView != null || windowManager == null) {
            return;
        }
        DisplayMetrics dm = displayMetrics();
        int type = Build.VERSION.SDK_INT >= Build.VERSION_CODES.O
                ? WindowManager.LayoutParams.TYPE_APPLICATION_OVERLAY
                : WindowManager.LayoutParams.TYPE_PHONE;
        params = new WindowManager.LayoutParams(
                orbPx,
                orbPx,
                type,
                WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE
                        | WindowManager.LayoutParams.FLAG_LAYOUT_NO_LIMITS,
                PixelFormat.TRANSLUCENT);
        params.gravity = Gravity.TOP | Gravity.START;
        int inset = Math.round(8 * dm.density);
        params.x = Math.max(0, dm.widthPixels - orbPx - inset);
        params.y = Math.round(dm.heightPixels * 0.58f);
        snappedRight = true;
        tucked = false;

        Drawable appIcon = null;
        try {
            appIcon = getPackageManager().getApplicationIcon(getApplicationInfo());
        } catch (RuntimeException ignored) {
        }
        orbView = new OrbView(this, appIcon);
        orbView.setOnTouchListener(new OrbTouchListener(dm.density));

        try {
            windowManager.addView(orbView, params);
            if (autoHide) {
                scheduleTuck();
            }
        } catch (RuntimeException e) {
            orbView = null;
        }
    }

    private void removeOrbView() {
        cancelTimers();
        if (orbView != null && windowManager != null) {
            try {
                windowManager.removeView(orbView);
            } catch (RuntimeException ignored) {
            }
        }
        orbView = null;
    }

    private void cancelTimers() {
        if (handler != null) {
            handler.removeCallbacks(tuckRunnable);
        }
        if (snapAnimator != null) {
            snapAnimator.cancel();
            snapAnimator = null;
        }
    }

    private void scheduleTuck() {
        if (handler == null) {
            return;
        }
        handler.removeCallbacks(tuckRunnable);
        if (autoHide) {
            handler.postDelayed(tuckRunnable, AUTO_HIDE_DELAY_MS);
        }
    }

    private int expandedX() {
        DisplayMetrics dm = displayMetrics();
        int inset = Math.round(8 * dm.density);
        return snappedRight ? Math.max(0, dm.widthPixels - orbPx - inset) : inset;
    }

    private int tuckedX() {
        DisplayMetrics dm = displayMetrics();
        int hidden = Math.round(orbPx * 0.58f);
        return snappedRight ? (dm.widthPixels - orbPx + hidden) : -hidden;
    }

    private void setTucked(boolean nextTucked, boolean animate) {
        if (orbView == null || params == null || windowManager == null) {
            return;
        }
        tucked = nextTucked;
        int targetX = tucked ? tuckedX() : expandedX();
        orbView.animate().alpha(tucked ? 0.54f : 1.0f).setDuration(180).start();
        if (animate) {
            animateXTo(targetX);
        } else {
            params.x = targetX;
            try {
                windowManager.updateViewLayout(orbView, params);
            } catch (RuntimeException ignored) {
            }
        }
    }

    private void animateXTo(int targetX) {
        if (orbView == null || params == null || windowManager == null) {
            return;
        }
        if (snapAnimator != null) {
            snapAnimator.cancel();
        }
        int startX = params.x;
        snapAnimator = ValueAnimator.ofInt(startX, targetX);
        snapAnimator.setDuration(200);
        snapAnimator.setInterpolator(new DecelerateInterpolator());
        snapAnimator.addUpdateListener(anim -> {
            if (orbView == null || params == null || windowManager == null) {
                return;
            }
            params.x = (int) anim.getAnimatedValue();
            try {
                windowManager.updateViewLayout(orbView, params);
            } catch (RuntimeException ignored) {
            }
        });
        snapAnimator.start();
    }

    private void openMainActivity() {
        Intent intent = new Intent(this, RustFlowsActivity.class);
        intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK
                | Intent.FLAG_ACTIVITY_REORDER_TO_FRONT
                | Intent.FLAG_ACTIVITY_SINGLE_TOP);
        try {
            startActivity(intent);
        } catch (RuntimeException ignored) {
        }
    }

    private final class OrbTouchListener implements View.OnTouchListener {
        private final float slopPx;
        private int startX;
        private int startY;
        private float downRawX;
        private float downRawY;
        private boolean moved;

        OrbTouchListener(float density) {
            this.slopPx = Math.max(10f, 8f * density);
        }

        @Override
        public boolean onTouch(View v, MotionEvent ev) {
            if (params == null || windowManager == null) {
                return false;
            }
            switch (ev.getActionMasked()) {
                case MotionEvent.ACTION_DOWN:
                    cancelTimers();
                    startX = params.x;
                    startY = params.y;
                    downRawX = ev.getRawX();
                    downRawY = ev.getRawY();
                    moved = false;
                    v.setAlpha(1.0f);
                    return true;
                case MotionEvent.ACTION_MOVE: {
                    float dx = ev.getRawX() - downRawX;
                    float dy = ev.getRawY() - downRawY;
                    if (!moved && (Math.abs(dx) > slopPx || Math.abs(dy) > slopPx)) {
                        moved = true;
                        tucked = false;
                    }
                    if (moved) {
                        DisplayMetrics dm = displayMetrics();
                        params.x = Math.round(startX + dx);
                        int maxY = Math.max(0, dm.heightPixels - orbPx);
                        params.y = Math.max(0, Math.min(maxY, Math.round(startY + dy)));
                        try {
                            windowManager.updateViewLayout(v, params);
                        } catch (RuntimeException ignored) {
                        }
                    }
                    return true;
                }
                case MotionEvent.ACTION_UP:
                case MotionEvent.ACTION_CANCEL:
                    if (!moved) {
                        if (tucked) {
                            setTucked(false, true);
                            scheduleTuck();
                        } else {
                            openMainActivity();
                            scheduleTuck();
                        }
                    } else {
                        DisplayMetrics dm = displayMetrics();
                        int centerX = params.x + orbPx / 2;
                        snappedRight = centerX >= dm.widthPixels / 2;
                        tucked = false;
                        animateXTo(expandedX());
                        scheduleTuck();
                    }
                    return true;
                default:
                    return false;
            }
        }
    }

    private static final class OrbView extends View {
        private final Paint bgPaint = new Paint(Paint.ANTI_ALIAS_FLAG);
        private final Paint ringPaint = new Paint(Paint.ANTI_ALIAS_FLAG);
        private final Paint dotPaint = new Paint(Paint.ANTI_ALIAS_FLAG);
        private final Paint dotHaloPaint = new Paint(Paint.ANTI_ALIAS_FLAG);
        private final Paint textPaint = new Paint(Paint.ANTI_ALIAS_FLAG);
        private final RectF oval = new RectF();
        private final Drawable icon;

        OrbView(Context ctx, Drawable icon) {
            super(ctx);
            this.icon = icon;
            bgPaint.setStyle(Paint.Style.FILL);
            bgPaint.setColor(Color.argb(232, 22, 27, 36));
            ringPaint.setStyle(Paint.Style.STROKE);
            ringPaint.setColor(Color.argb(215, 72, 162, 255));
            dotPaint.setStyle(Paint.Style.FILL);
            dotPaint.setColor(Color.rgb(34, 197, 94));
            dotHaloPaint.setStyle(Paint.Style.FILL);
            dotHaloPaint.setColor(Color.rgb(22, 27, 36));
            textPaint.setColor(Color.WHITE);
            textPaint.setTextAlign(Paint.Align.CENTER);
            textPaint.setFakeBoldText(true);
        }

        @Override
        protected void onDraw(Canvas canvas) {
            int w = getWidth();
            int h = getHeight();
            if (w <= 0 || h <= 0) {
                return;
            }
            float pad = Math.max(3f, w * 0.06f);
            float cx = w * 0.5f;
            float cy = h * 0.5f;
            float r = Math.min(w, h) * 0.5f - pad;

            canvas.drawCircle(cx, cy, r, bgPaint);
            ringPaint.setStrokeWidth(Math.max(2f, w * 0.045f));
            oval.set(cx - r, cy - r, cx + r, cy + r);
            canvas.drawOval(oval, ringPaint);

            if (icon != null) {
                int half = Math.round(r * 0.56f);
                icon.setBounds(
                        Math.round(cx) - half,
                        Math.round(cy) - half,
                        Math.round(cx) + half,
                        Math.round(cy) + half);
                icon.draw(canvas);
            } else {
                textPaint.setTextSize(r * 0.72f);
                float baseline = cy - (textPaint.descent() + textPaint.ascent()) * 0.5f;
                canvas.drawText("RF", cx, baseline, textPaint);
            }

            float dotR = Math.max(4f, r * 0.22f);
            float dotX = cx + r * 0.62f;
            float dotY = cy + r * 0.62f;
            canvas.drawCircle(dotX, dotY, dotR + Math.max(2f, w * 0.03f), dotHaloPaint);
            canvas.drawCircle(dotX, dotY, dotR, dotPaint);
        }
    }
}
