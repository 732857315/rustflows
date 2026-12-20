package dev.rustflows;

import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.SharedPreferences;

/**
 * Starts the silent background standby / floating orb service after device boot or app update
 * when the user explicitly opted into silent background autostart in RustFlows settings.
 */
public class RustFlowsBootReceiver extends BroadcastReceiver {
    static final String PREFS_NAME = "rustflows_android_prefs";
    static final String KEY_BOOT_AUTOSTART = "boot_autostart";
    static final String KEY_ORB_AUTO_HIDE = "orb_auto_hide";

    @Override
    public void onReceive(Context context, Intent intent) {
        if (context == null || intent == null) {
            return;
        }
        String action = intent.getAction();
        if (!Intent.ACTION_BOOT_COMPLETED.equals(action)
                && !Intent.ACTION_MY_PACKAGE_REPLACED.equals(action)) {
            return;
        }
        SharedPreferences sp = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE);
        if (!sp.getBoolean(KEY_BOOT_AUTOSTART, false)) {
            return;
        }
        boolean autoHide = sp.getBoolean(KEY_ORB_AUTO_HIDE, true);
        RustFlowsOrbService.startOrUpdate(context, autoHide);
    }
}
