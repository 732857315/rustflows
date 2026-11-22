package dev.rustflows;

import android.app.Activity;
import android.graphics.Typeface;
import android.os.Bundle;
import android.widget.ScrollView;
import android.widget.TextView;

/**
 * RustFlows Android 外壳：只负责加载 librustflows.so 并显示其返回的文本，不包含产品逻辑。
 * 本地方法实现在 apps/rustflows/src/ffi.rs。
 */
public final class MainActivity extends Activity {
    static {
        System.loadLibrary("rustflows");
    }

    private static native String nativeInfo();

    private static native String nativeSelfTest();

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);

        TextView text = new TextView(this);
        text.setTypeface(Typeface.MONOSPACE);
        text.setTextIsSelectable(true);
        int pad = (int) (16 * getResources().getDisplayMetrics().density);
        text.setPadding(pad, pad, pad, pad);
        text.setText(nativeInfo() + "\n\n" + nativeSelfTest());

        ScrollView scroll = new ScrollView(this);
        // targetSdk 35 起默认全面屏绘制，留出系统栏区域。
        scroll.setFitsSystemWindows(true);
        scroll.addView(text);
        setContentView(scroll);
    }
}
