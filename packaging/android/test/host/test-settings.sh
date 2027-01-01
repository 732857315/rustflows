#!/bin/bash
# Compile the real launcher against deterministic Activity and PackageManager doubles.
set -eu
src=$(cd "$(dirname "$0")/../../java/dev/rustflows" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cd "$tmp"
mkdir -p android/{app,content/pm,net,os,provider}
cat > android/app/Activity.java <<'JAVA'
package android.app;
import android.content.*;
import android.content.pm.*;
import java.util.*;
public class Activity {
    public final PackageManager pm = new PackageManager();
    public final AppOpsManager ops = new AppOpsManager();
    public final List<String> attempts = new ArrayList<>();
    public boolean closed;
    public String blocked;
    public boolean isDestroyed(){ return closed; }
    public boolean isFinishing(){ return false; }
    public String getPackageName(){ return "dev.rustflows"; }
    public PackageManager getPackageManager(){ return pm; }
    public <T> T getSystemService(Class<T> type){ return type.cast(ops); }
    public void startActivity(Intent intent){
        attempts.add(intent.target.name);
        if (intent.target.name.equals(blocked)) throw new SecurityException();
    }
}
JAVA
cat > android/app/AppOpsManager.java <<'JAVA'
package android.app;
public class AppOpsManager {
    public static final int MODE_IGNORED=1, MODE_ERRORED=2;
    public int mode;
    public int unsafeCheckOpNoThrow(String op,int uid,String pkg){ return mode; }
}
JAVA
cat > android/content/ComponentName.java <<'JAVA'
package android.content;
public class ComponentName {
    public final String name;
    public ComponentName(String pkg,String cls){ name=pkg+"/"+cls; }
    public boolean equals(Object o){return o instanceof ComponentName && name.equals(((ComponentName)o).name);}
    public int hashCode(){return name.hashCode();}
}
JAVA
cat > android/content/Intent.java <<'JAVA'
package android.content;
public class Intent {
    public static final int FLAG_ACTIVITY_NEW_TASK=1;
    public ComponentName target;
    private String action;
    public Intent(String s,android.net.Uri... data){ action=s; }
    public Intent(Intent i){ action=i.action; }
    public Intent setComponent(ComponentName n){target=n; return this;}
    public Intent addFlags(int f){return this;}
    public String getAction(){return action;}
}
JAVA
cat > android/content/pm/PackageManager.java <<'JAVA'
package android.content.pm;
import android.content.*;
import java.util.*;
public class PackageManager {
    public static final int MATCH_SYSTEM_ONLY=1, MATCH_DEFAULT_ONLY=2;
    public static class NameNotFoundException extends Exception {}
    public ActivityInfo list;
    public List<ResolveInfo> settings=List.of(), details=List.of();
    public ActivityInfo getActivityInfo(ComponentName n,int flags) throws NameNotFoundException {return list;}
    public List<ResolveInfo> queryIntentActivities(Intent intent,int flags){
        if ((flags & MATCH_SYSTEM_ONLY) == 0) throw new AssertionError();
        return intent.getAction().equals("a11y") ? settings : details;
    }
}
JAVA
cat > android/content/pm/ActivityInfo.java <<'JAVA'
package android.content.pm;
public class ActivityInfo {
    public boolean enabled=true, exported=true;
    public String packageName,name;
    public ApplicationInfo applicationInfo=new ApplicationInfo();
}
JAVA
echo 'package android.content.pm; public class ApplicationInfo {public boolean enabled=true; public static final int FLAG_SYSTEM=1; public int flags=1;}' > android/content/pm/ApplicationInfo.java
echo 'package android.content.pm; public class ResolveInfo {public ActivityInfo activityInfo=new ActivityInfo();}' > android/content/pm/ResolveInfo.java
echo 'package android.net; public class Uri {public static Uri fromParts(String scheme,String pkg,String suffix){if(!pkg.equals("dev.rustflows"))throw new AssertionError(); return new Uri();}}' > android/net/Uri.java
echo 'package android.os; public class Build { public static class VERSION {public static int SDK_INT=35;} }' > android/os/Build.java
echo 'package android.os; public class Process {public static int myUid(){return 1;}}' > android/os/Process.java
echo 'package android.provider; public class Settings {public static final String ACTION_ACCESSIBILITY_SETTINGS="a11y",ACTION_APPLICATION_DETAILS_SETTINGS="details";}' > android/provider/Settings.java
cat > SettingsTest.java <<'JAVA'
package dev.rustflows;
import android.app.Activity;
import android.content.pm.*;
import java.util.List;

public class SettingsTest {
    static ResolveInfo handler(String pkg,String cls) {
        ResolveInfo ri=new ResolveInfo();
        ri.activityInfo.packageName=pkg;
        ri.activityInfo.name=cls;
        return ri;
    }
    static void expect(Activity activity,boolean ok,String... targets) {
        if(AccessibilitySettingsLauncher.open(activity)!=ok || !activity.attempts.equals(List.of(targets))) {
            throw new AssertionError(activity.attempts);
        }
        activity.attempts.clear();
    }
    public static void main(String[] args) {
        Activity a=new Activity();
        ResolveInfo relay=handler("com.oculus.vrshell","Relay");
        ResolveInfo fake=handler("foreign","Fake");
        fake.activityInfo.applicationInfo.flags=0;
        ResolveInfo privatePage=handler("vendor","Hidden");
        privatePage.activityInfo.exported=false;
        ResolveInfo disabled=handler("vendor","Disabled");
        disabled.activityInfo.enabled=false;
        a.pm.settings=List.of(relay,fake,privatePage,disabled,handler("vendor","vr.AndroidIntentsRelayActivity"));
        expect(a,false);
        a.pm.list=handler("com.android.settings","List").activityInfo;
        expect(a,true,"com.android.settings/List");
        a.pm.settings=List.of(relay,handler("com.android.settings","List"),handler("vendor","Access"));
        a.blocked="com.android.settings/List";
        expect(a,true,"com.android.settings/List","vendor/Access");
        a.pm.details=List.of(handler("vendor","Details"));
        a.ops.mode=2;
        expect(a,true,"vendor/Details");
        a.blocked="vendor/Details";
        expect(a,true,"vendor/Details","com.android.settings/List");
        a.pm.list=null;
        a.ops.mode=0;
        a.blocked=null;
        a.pm.settings=List.of(relay);
        expect(a,true,"vendor/Details");
        a.closed=true;
        expect(a,false);
        System.out.println("7 settings routing checks passed");
    }
}
JAVA
"$JAVA_HOME/bin/javac" --release 11 -encoding UTF-8 -d . android/*/*.java android/content/pm/*.java "$src/AccessibilitySettingsLauncher.java" SettingsTest.java
"$JAVA_HOME/bin/java" -cp . dev.rustflows.SettingsTest
