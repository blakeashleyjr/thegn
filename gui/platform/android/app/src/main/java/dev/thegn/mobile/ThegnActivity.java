package dev.thegn.mobile;

import android.app.NativeActivity;
import android.graphics.Insets;
import android.os.Build;
import android.os.Bundle;
import android.view.WindowInsets;

/**
 * The native activity, plus the one thing native code cannot do: hear about
 * changed window insets, which Android reports to views only, on the UI thread.
 */
public final class ThegnActivity extends NativeActivity {
    static {
        // NativeActivity opens the library too, but only this makes its
        // exported Java methods resolvable.
        System.loadLibrary("thegn_gui");
    }

    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        getWindow().getDecorView().setOnApplyWindowInsetsListener((view, insets) -> {
            forward(insets);
            return view.onApplyWindowInsets(insets);
        });
    }

    @SuppressWarnings("deprecation")
    private static void forward(WindowInsets insets) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            Insets covered = insets.getInsets(WindowInsets.Type.systemBars()
                    | WindowInsets.Type.displayCutout()
                    | WindowInsets.Type.ime());
            insetsChanged(covered.left, covered.top, covered.right, covered.bottom);
        } else {
            // These include the keyboard, given the manifest's adjustResize.
            insetsChanged(insets.getSystemWindowInsetLeft(), insets.getSystemWindowInsetTop(),
                    insets.getSystemWindowInsetRight(), insets.getSystemWindowInsetBottom());
        }
    }

    /** Implemented in gui/thegn-gui/src/shell/insets.rs. Copies the values and returns. */
    private static native void insetsChanged(int left, int top, int right, int bottom);
}
