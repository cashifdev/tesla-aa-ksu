import android.net.IIntResultListener;
import android.os.IBinder;
import android.os.Looper;
import java.lang.reflect.*;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;

public class HotspotCtl {
    private static Object getTetheringConnector() throws Exception {
        Class<?> sm = Class.forName("android.os.ServiceManager");
        IBinder b = (IBinder) sm.getMethod("getService", String.class).invoke(null, "tethering");
        if (b == null) throw new RuntimeException("tethering service binder is null");
        Class<?> stub = Class.forName("android.net.ITetheringConnector$Stub");
        return stub.getMethod("asInterface", IBinder.class).invoke(null, b);
    }

    private static IIntResultListener makeListener(final CountDownLatch latch, final AtomicInteger out) {
        return new IIntResultListener.Stub() {
            @Override
            public void onResult(int resultCode) {
                out.set(resultCode);
                latch.countDown();
            }
        };
    }

    private static void setFieldIfExists(Object obj, String name, Object val) {
        try {
            Field f = obj.getClass().getField(name);
            f.setAccessible(true);
            f.set(obj, val);
        } catch (Throwable ignored) {}
    }

    private static Method findMethod(Class<?> cls, String name) {
        for (Method m : cls.getMethods()) {
            if (m.getName().equals(name)) return m;
        }
        return null;
    }

    private static Object buildWifiTetheringParcel(String pkg) throws Exception {
        try {
            Class<?> builderCls = Class.forName("android.net.TetheringManager$TetheringRequest$Builder");
            Object builder = builderCls.getConstructor(int.class).newInstance(0); // TETHERING_WIFI
            try { builderCls.getMethod("setExemptFromEntitlementCheck", boolean.class).invoke(builder, true); } catch (Throwable ignored) {}
            try { builderCls.getMethod("setShouldShowEntitlementUi", boolean.class).invoke(builder, false); } catch (Throwable ignored) {}
            Object reqObj = builderCls.getMethod("build").invoke(builder);
            Object parcel = reqObj.getClass().getMethod("getParcel").invoke(reqObj);
            setFieldIfExists(parcel, "packageName", pkg);
            setFieldIfExists(parcel, "uid", 0);
            return parcel;
        } catch (Throwable t) {
            Class<?> trpCls = Class.forName("android.net.TetheringRequestParcel");
            Object parcel = trpCls.getDeclaredConstructor().newInstance();
            setFieldIfExists(parcel, "tetheringType", 0);
            setFieldIfExists(parcel, "connectivityScope", 1);
            setFieldIfExists(parcel, "exemptFromEntitlementCheck", true);
            setFieldIfExists(parcel, "showProvisioningUi", false);
            setFieldIfExists(parcel, "packageName", pkg);
            setFieldIfExists(parcel, "uid", 0);
            return parcel;
        }
    }

    public static void main(String[] args) {
        try {
            if (Looper.getMainLooper() == null) {
                Looper.prepareMainLooper();
            }
            String cmd = args.length > 0 ? args[0] : "check";
            Object conn = getTetheringConnector();
            final CountDownLatch latch = new CountDownLatch(1);
            final AtomicInteger resultCode = new AtomicInteger(-99);
            IIntResultListener listener = makeListener(latch, resultCode);
            String pkg = "com.android.shell";

            if ("check".equals(cmd)) {
                Object p = buildWifiTetheringParcel(pkg);
                System.out.println("parcel=" + p);
                Method m = findMethod(conn.getClass(), "isTetheringSupported");
                m.invoke(conn, pkg, null, listener);
                latch.await(5, TimeUnit.SECONDS);
                System.out.println("isTetheringSupported=" + resultCode.get());
                System.exit(resultCode.get() == 0 ? 0 : 1);
            } else if ("on".equals(cmd)) {
                Object req = buildWifiTetheringParcel(pkg);
                Method m = findMethod(conn.getClass(), "startTethering");
                m.invoke(conn, req, pkg, null, listener);
                latch.await(10, TimeUnit.SECONDS);
                System.out.println("startTethering=" + resultCode.get());
                System.exit(resultCode.get() == 0 ? 0 : 1);
            } else if ("off".equals(cmd)) {
                Method m = findMethod(conn.getClass(), "stopTethering");
                m.invoke(conn, 0, pkg, null, listener);
                latch.await(10, TimeUnit.SECONDS);
                System.out.println("stopTethering=" + resultCode.get());
                System.exit(resultCode.get() == 0 ? 0 : 1);
            } else {
                System.err.println("Usage: HotspotCtl {check|on|off}");
                System.exit(2);
            }
        } catch (Throwable t) {
            t.printStackTrace();
            System.exit(2);
        }
    }
}
