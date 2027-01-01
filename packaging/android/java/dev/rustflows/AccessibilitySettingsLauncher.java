package dev.rustflows;

import android.app.Activity;
import android.app.AppOpsManager;
import android.content.ComponentName;
import android.content.Intent;
import android.content.pm.ActivityInfo;
import android.content.pm.PackageManager;
import android.content.pm.ResolveInfo;
import android.net.Uri;
import android.os.Build;
import android.provider.Settings;

import java.util.LinkedHashSet;
import java.util.List;
import java.util.Set;

/** A launch request never grants access. Only a live service can report that it is ready. */
final class AccessibilitySettingsLauncher {
    private AccessibilitySettingsLauncher() {}

    static boolean open(Activity activity) {
        if (activity == null || activity.isFinishing() || activity.isDestroyed()) {
            return false;
        }
        Intent settings = new Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS);
        Intent details = new Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS,
                Uri.fromParts("package", activity.getPackageName(), null));
        // Sideloaded builds may require a manual step on the app's own details page.
        return restricted(activity)
                ? launch(activity, details) || launch(activity, settings)
                : launch(activity, settings) || launch(activity, details);
    }

    @SuppressWarnings("deprecation")
    static boolean restricted(Activity activity) {
        if (Build.VERSION.SDK_INT < 33) {
            return false;
        }
        try {
            AppOpsManager ops = activity.getSystemService(AppOpsManager.class);
            if (ops != null) {
                int mode = ops.unsafeCheckOpNoThrow("android:access_restricted_settings",
                        android.os.Process.myUid(), activity.getPackageName());
                return mode == AppOpsManager.MODE_ERRORED || mode == AppOpsManager.MODE_IGNORED;
            }
        } catch (RuntimeException ignored) {
            // Some Android variants do not expose this operation.
        }
        return false;
    }

    @SuppressWarnings("deprecation")
    private static boolean launch(Activity activity, Intent intent) {
        PackageManager pm = activity.getPackageManager();
        Set<ComponentName> targets = new LinkedHashSet<>();
        if (Settings.ACTION_ACCESSIBILITY_SETTINGS.equals(intent.getAction())) {
            // Horizon OS may resolve the implicit action only to a shell relay.
            ComponentName list = new ComponentName("com.android.settings",
                    "com.android.settings.Settings$AccessibilitySettingsActivity");
            try {
                addIfUsable(targets, pm.getActivityInfo(list, PackageManager.MATCH_SYSTEM_ONLY));
            } catch (PackageManager.NameNotFoundException | RuntimeException ignored) {
                // An OEM may provide a different settings component.
            }
        }
        try {
            List<ResolveInfo> matches = pm.queryIntentActivities(intent,
                    PackageManager.MATCH_SYSTEM_ONLY | PackageManager.MATCH_DEFAULT_ONLY);
            if (matches != null) {
                for (ResolveInfo match : matches) {
                    if (match != null) {
                        addIfUsable(targets, match.activityInfo);
                    }
                }
            }
        } catch (RuntimeException ignored) {
            // A failure to query other handlers must not discard an explicit target.
        }
        for (ComponentName target : targets) {
            try {
                activity.startActivity(new Intent(intent).setComponent(target)
                        .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
                return true;
            } catch (RuntimeException ignored) {
                // The component can disappear or require a permission we do not have.
            }
        }
        return false;
    }

    private static void addIfUsable(Set<ComponentName> targets, ActivityInfo info) {
        if (isUsable(info)) {
            targets.add(new ComponentName(info.packageName, info.name));
        }
    }

    static boolean isUsable(ActivityInfo info) {
        if (info == null || !info.enabled || !info.exported
                || info.applicationInfo == null || !info.applicationInfo.enabled
                || (info.applicationInfo.flags & android.content.pm.ApplicationInfo.FLAG_SYSTEM) == 0
                || info.packageName == null || info.name == null
                || "com.oculus.vrshell".equals(info.packageName)
                || info.name.endsWith(".AndroidIntentsRelayActivity")) {
            return false;
        }
        return true;
    }
}
