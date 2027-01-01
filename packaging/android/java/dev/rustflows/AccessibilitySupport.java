package dev.rustflows;

import java.util.ArrayList;
import java.util.List;

/**
 * Pure-Java accessibility status classification and Settings launch planner shared by
 * {@link RustFlowsActivity} and host-JVM regression tests.
 *
 * <p>Explicitly separates real service binding, enabled-but-unbound state, Android 13+/Horizon OS
 * {@code ACCESS_RESTRICTED_SETTINGS} denial, and VrShell intent relay dead-ends so RustFlows
 * never treats a dead VrShell relay launch as success and never bypasses OS authorization.
 */
final class AccessibilitySupport {
    // Status codes shared with crates/rf-sys-android/src/host.rs & rf-platform-api.
    static final int STATUS_NOT_ENABLED = 0;
    static final int STATUS_CONNECTED = 1;
    static final int STATUS_ENABLED_UNBOUND = 2;
    static final int STATUS_RESTRICTED = 3;
    static final int STATUS_UNAVAILABLE = 4;

    // Open-settings outcome codes shared with crates/rf-sys-android/src/host.rs & rf-platform-api.
    static final int OPEN_UNAVAILABLE = 0;
    static final int OPEN_SERVICE_DETAILS = 1;
    static final int OPEN_ACCESSIBILITY_SETTINGS = 2;
    static final int OPEN_APP_DETAILS_FOR_RESTRICTED = 3;
    static final int OPEN_APP_DETAILS_FALLBACK = 4;

    // Candidate target categories.
    static final int TARGET_SERVICE_DETAILS = 1;
    static final int TARGET_A11Y_LIST = 2;
    static final int TARGET_IMPLICIT_A11Y = 3;
    static final int TARGET_APP_DETAILS = 4;

    static final String SETTINGS_PACKAGE = "com.android.settings";
    static final String CLS_A11Y_DETAILS =
            "com.android.settings.Settings$AccessibilityDetailsSettingsActivity";
    static final String CLS_A11Y_LIST =
            "com.android.settings.Settings$AccessibilitySettingsActivity";
    static final String CLS_APP_DETAILS =
            "com.android.settings.applications.InstalledAppDetails";
    static final String VRSHELL_PACKAGE = "com.oculus.vrshell";
    static final String VRSHELL_RELAY_CLASS =
            "com.oculus.vrshell.intents.AndroidIntentsRelayActivity";

    static final class LaunchCandidate {
        final int targetKind;
        final String packageName;
        final String className;
        final boolean exported;

        LaunchCandidate(int targetKind, String packageName, String className, boolean exported) {
            this.targetKind = targetKind;
            this.packageName = packageName != null ? packageName : "";
            this.className = className != null ? className : "";
            this.exported = exported;
        }
    }

    private AccessibilitySupport() {}

    /**
     * Returns {@code true} if the resolved activity is Meta Quest's VrShell intent relay, which
     * silently swallows Accessibility / App Details intents without exposing the Settings UI.
     */
    static boolean isBlockedRelayComponent(String packageName, String className) {
        if (packageName == null) {
            return true;
        }
        String pkg = packageName.trim();
        String cls = className != null ? className.trim() : "";
        if (pkg.isEmpty() || cls.isEmpty()) {
            return true;
        }
        if (VRSHELL_PACKAGE.equals(pkg)) {
            return true;
        }
        return cls.endsWith(".AndroidIntentsRelayActivity")
                || VRSHELL_RELAY_CLASS.equals(cls);
    }

    /**
     * Checks whether {@code Settings.Secure.ENABLED_ACCESSIBILITY_SERVICES} contains our service
     * in either full ({@code pkg/pkg.Service}) or shorthand ({@code pkg/.Service}) notation.
     */
    static boolean isServiceListedInSettings(
            String enabledServices, String packageName, String serviceClassName) {
        if (enabledServices == null
                || enabledServices.isEmpty()
                || packageName == null
                || serviceClassName == null) {
            return false;
        }
        String full = packageName + "/" + serviceClassName;
        String shortCls =
                serviceClassName.startsWith(packageName + ".")
                        ? serviceClassName.substring(packageName.length())
                        : serviceClassName;
        String shorthand = packageName + "/" + shortCls;
        for (String entry : enabledServices.split(":")) {
            String trimmed = entry.trim();
            if (trimmed.equalsIgnoreCase(full) || trimmed.equalsIgnoreCase(shorthand)) {
                return true;
            }
        }
        return false;
    }

    /**
     * Classifies the live accessibility state in priority order:
     * connected > enabled-but-unbound > restricted > unavailable > not-enabled.
     */
    static int classifyStatus(
            boolean serviceBound,
            boolean accessibilityEnabledSetting,
            String enabledServicesSetting,
            String packageName,
            String serviceClassName,
            boolean restrictedSettingsDenied,
            boolean hasUsableAccessibilityEntry,
            boolean hasUsableAppDetailsEntry) {
        if (serviceBound) {
            return STATUS_CONNECTED;
        }
        if (accessibilityEnabledSetting
                && isServiceListedInSettings(enabledServicesSetting, packageName, serviceClassName)) {
            return STATUS_ENABLED_UNBOUND;
        }
        if (restrictedSettingsDenied) {
            return STATUS_RESTRICTED;
        }
        if (!hasUsableAccessibilityEntry && !hasUsableAppDetailsEntry) {
            return STATUS_UNAVAILABLE;
        }
        if (!hasUsableAccessibilityEntry) {
            return STATUS_UNAVAILABLE;
        }
        return STATUS_NOT_ENABLED;
    }

    /**
     * Filters out non-exported and VrShell relay handlers and returns the ordered launch plan.
     *
     * <p>When {@code status == STATUS_RESTRICTED}, App Details is prioritized first so the user
     * can manually allow restricted settings ({@code ⋮ -> Allow restricted settings}) before
     * toggling Accessibility. Otherwise explicit Accessibility Details -> Accessibility List ->
     * non-relay implicit Accessibility -> App Details fallback.
     */
    static List<LaunchCandidate> planLaunchOrder(int status, List<LaunchCandidate> candidates) {
        List<LaunchCandidate> usable = new ArrayList<>();
        if (candidates != null) {
            for (LaunchCandidate c : candidates) {
                if (c != null
                        && c.exported
                        && !isBlockedRelayComponent(c.packageName, c.className)) {
                    usable.add(c);
                }
            }
        }
        int[] order =
                status == STATUS_RESTRICTED
                        ? new int[] {
                            TARGET_APP_DETAILS,
                            TARGET_SERVICE_DETAILS,
                            TARGET_A11Y_LIST,
                            TARGET_IMPLICIT_A11Y,
                        }
                        : new int[] {
                            TARGET_SERVICE_DETAILS,
                            TARGET_A11Y_LIST,
                            TARGET_IMPLICIT_A11Y,
                            TARGET_APP_DETAILS,
                        };
        List<LaunchCandidate> ordered = new ArrayList<>();
        for (int kind : order) {
            for (LaunchCandidate c : usable) {
                if (c.targetKind == kind) {
                    boolean dup = false;
                    for (LaunchCandidate existing : ordered) {
                        if (existing.packageName.equals(c.packageName)
                                && existing.className.equals(c.className)) {
                            dup = true;
                            break;
                        }
                    }
                    if (!dup) {
                        ordered.add(c);
                    }
                }
            }
        }
        return ordered;
    }

    /** Maps a successfully launched target kind + current status to an outcome code. */
    static int outcomeForTarget(int status, int targetKind) {
        switch (targetKind) {
            case TARGET_SERVICE_DETAILS:
                return OPEN_SERVICE_DETAILS;
            case TARGET_A11Y_LIST:
            case TARGET_IMPLICIT_A11Y:
                return OPEN_ACCESSIBILITY_SETTINGS;
            case TARGET_APP_DETAILS:
                return status == STATUS_RESTRICTED
                        ? OPEN_APP_DETAILS_FOR_RESTRICTED
                        : OPEN_APP_DETAILS_FALLBACK;
            default:
                return OPEN_UNAVAILABLE;
        }
    }
}
