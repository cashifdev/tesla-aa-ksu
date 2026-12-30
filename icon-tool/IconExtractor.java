import android.content.Context;
import android.content.pm.ApplicationInfo;
import android.content.pm.PackageManager;
import android.content.res.Resources;
import android.graphics.Bitmap;
import android.graphics.Canvas;
import android.graphics.Path;
import android.graphics.RectF;
import android.graphics.drawable.Drawable;
import android.os.Looper;
import android.util.DisplayMetrics;
import java.io.File;
import java.io.FileOutputStream;
import java.lang.reflect.Method;

public class IconExtractor {
    public static void main(String[] args) {
        if (args.length < 2) {
            System.err.println("Usage: IconExtractor <pkg> <out.png> [size]");
            System.exit(2);
        }
        String pkg = args[0];
        String outPath = args[1];
        int size = args.length >= 3 ? Integer.parseInt(args[2]) : 96;
        try {
            if (Looper.getMainLooper() == null) Looper.prepareMainLooper();
            Class<?> atCls = Class.forName("android.app.ActivityThread");
            Method sysMain = atCls.getMethod("systemMain");
            Object at = sysMain.invoke(null);
            Context ctx = (Context) atCls.getMethod("getSystemContext").invoke(at);
            PackageManager pm = ctx.getPackageManager();
            ApplicationInfo ai = pm.getApplicationInfo(pkg, 0);
            Resources res = pm.getResourcesForApplication(ai);
            Drawable d = null;
            if (ai.icon != 0) {
                try {
                    d = res.getDrawableForDensity(ai.icon, DisplayMetrics.DENSITY_XXXHIGH, null);
                } catch (Throwable ignored) {}
                if (d == null) {
                    d = res.getDrawable(ai.icon, null);
                }
            }
            if (d == null) {
                throw new RuntimeException("No icon resource for " + pkg);
            }

            Bitmap bmp = Bitmap.createBitmap(size, size, Bitmap.Config.ARGB_8888);
            Canvas c = new Canvas(bmp);
            Path clip = new Path();
            float r = size * 0.22f;
            clip.addRoundRect(new RectF(0, 0, size, size), r, r, Path.Direction.CW);
            c.clipPath(clip);
            d.setBounds(0, 0, size, size);
            d.draw(c);

            File out = new File(outPath);
            File parent = out.getParentFile();
            if (parent != null) parent.mkdirs();
            File tmp = new File(outPath + ".tmp");
            try (FileOutputStream fos = new FileOutputStream(tmp)) {
                bmp.compress(Bitmap.CompressFormat.PNG, 92, fos);
            }
            if (!tmp.renameTo(out)) {
                tmp.delete();
                throw new RuntimeException("rename failed");
            }
            System.out.println("OK " + out.length());
        } catch (Throwable t) {
            t.printStackTrace();
            System.exit(1);
        }
    }
}
