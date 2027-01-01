#!/bin/bash
# Host-side service tests. Keep all simulated framework classes outside the APK.
set -eu
src=$(cd "$(dirname "$0")/../../java/dev/rustflows" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp"/android/{accessibilityservice,content,graphics,os,util,view/accessibility}
stub() {
    local path=${1%/*}
    { echo "package ${path//\//.};"; cat; } > "$tmp/$1.java"
}
stub android/os/Looper <<'JAVA'
public class Looper { public static Looper getMainLooper(){return new Looper();} }
JAVA
stub android/os/Handler <<'JAVA'
import java.util.ArrayList;
public class Handler {
    public static final ArrayList<Runnable> queue = new ArrayList<>();
    public Handler(Looper l){}
    public void postDelayed(Runnable r,long delay){queue.add(r);}
    public void removeCallbacks(Runnable r){queue.remove(r);}
}
JAVA
stub android/os/SystemClock <<'JAVA'
public class SystemClock {
    public static long now;
    public static long uptimeMillis(){return now;}
}
JAVA
stub android/os/Build <<'JAVA'
public class Build {
    public static class VERSION {public static int SDK_INT=35;}
    public static class VERSION_CODES {public static int O=26, R=30, UPSIDE_DOWN_CAKE=34;}
}
JAVA
stub android/os/Bundle <<'JAVA'
public class Bundle extends java.util.HashMap<String,Object> {
    public void putCharSequence(String k,CharSequence s){put(k,s);}
    public void putInt(String k,int i){put(k,i);}
}
JAVA
stub android/util/Log <<'JAVA'
public class Log {public static void w(String tag,String msg){}}
JAVA
stub android/content/Intent <<'JAVA'
public class Intent {}
JAVA
stub android/graphics/Path <<'JAVA'
public class Path {public void moveTo(float x,float y){} public void lineTo(float x,float y){}}
JAVA
stub android/view/accessibility/AccessibilityEvent <<'JAVA'
public class AccessibilityEvent {}
JAVA
stub android/view/accessibility/AccessibilityNodeInfo <<'JAVA'
import android.os.Bundle;
public class AccessibilityNodeInfo {
    public static final int ACTION_SET_TEXT=1,ACTION_SET_SELECTION=2,ACTION_COPY=3,ACTION_CUT=4,
            ACTION_PASTE=5,FOCUS_INPUT=6;
    public static final String ACTION_ARGUMENT_SELECTION_START_INT="start",
            ACTION_ARGUMENT_SELECTION_END_INT="end",ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE="text";
    public static class AccessibilityAction {
        public static AccessibilityAction ACTION_IME_ENTER=new AccessibilityAction();
        public int getId(){return 7;}
    }
    public String text="";
    public int a,b;
    public int getTextSelectionStart(){return a;}
    public int getTextSelectionEnd(){return b;}
    public String getText(){return text;}
    public boolean performAction(int code){return false;}
    public boolean performAction(int code,Bundle bundle){
        if(code==ACTION_SET_TEXT) text=(String)bundle.get("text");
        if(code==ACTION_SET_SELECTION){ a=(int)bundle.get("start"); b=(int)bundle.get("end"); }
        return true;
    }
    public AccessibilityNodeInfo findFocus(int kind){return this;}
    public boolean isMultiLine(){return true;}
    public boolean isShowingHintText(){return false;}
    public boolean isEditable(){return true;}
    public void recycle(){}
}
JAVA
stub android/accessibilityservice/GestureDescription <<'JAVA'
import android.graphics.Path;
public class GestureDescription {
    public static class StrokeDescription {
        public StrokeDescription(Path p,long start,long duration,boolean...keep){}
        public StrokeDescription continueStroke(Path p,long start,long duration,boolean keep){return this;}
    }
    public static class Builder {
        public Builder addStroke(StrokeDescription s){return this;}
        public GestureDescription build(){return new GestureDescription();}
    }
}
JAVA
stub android/accessibilityservice/AccessibilityService <<'JAVA'
import android.view.accessibility.*;
public class AccessibilityService {
    public static class GestureResultCallback {
        public void onCompleted(GestureDescription g){}
        public void onCancelled(GestureDescription g){}
    }
    public int count;
    public GestureResultCallback last;
    public final AccessibilityNodeInfo editor=new AccessibilityNodeInfo();
    public boolean dispatchGesture(GestureDescription g,GestureResultCallback cb,android.os.Handler h){
        count++;
        last=cb;
        return true;
    }
    public AccessibilityNodeInfo getRootInActiveWindow(){return editor;}
    protected void onServiceConnected(){}
    public void onAccessibilityEvent(AccessibilityEvent e){}
    public void onInterrupt(){}
    public boolean onUnbind(android.content.Intent i){return false;}
    public void onDestroy(){}
    public boolean performGlobalAction(int action){return true;}
}
JAVA
echo 'package dev.rustflows; final class RustFlowsActivity {static void notifyAccessibilityStateChanged(){}}' > "$tmp/RustFlowsActivity.java"
"$JAVA_HOME/bin/javac" "$tmp/RustFlowsActivity.java" --release 11 -encoding UTF-8 -d "$tmp" "$tmp"/android/*/*.java \
    "$tmp"/android/view/accessibility/*.java "$src/RustFlowsAccessibilityService.java" "$src/LiveInputEngine.java" "$(dirname "$0")"/ServiceTest.java
"$JAVA_HOME/bin/java" -cp "$tmp" dev.rustflows.ServiceTest
