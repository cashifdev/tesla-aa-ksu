import android.content.AttributionSource;
import android.content.ComponentName;
import android.content.Context;
import android.content.Intent;
import android.content.pm.ActivityInfo;
import android.content.pm.PackageManager;
import android.content.pm.ResolveInfo;
import android.graphics.Rect;
import android.hardware.display.DisplayManager;
import android.hardware.display.VirtualDisplay;
import android.hardware.display.VirtualDisplayConfig;
import android.media.MediaCodec;
import android.media.MediaCodecInfo;
import android.media.MediaFormat;
import android.os.Binder;
import android.os.Build;
import android.os.Bundle;
import android.os.IBinder;
import android.os.Looper;
import android.os.Parcel;
import android.os.PowerManager;
import android.os.RemoteException;
import android.os.SystemClock;
import android.view.Display;
import android.view.InputDevice;
import android.view.InputEvent;
import android.view.KeyCharacterMap;
import android.view.KeyEvent;
import android.view.MotionEvent;
import android.view.Surface;
import android.view.SurfaceControl;

import org.json.JSONArray;
import org.json.JSONObject;

import java.io.BufferedInputStream;
import java.io.BufferedOutputStream;
import java.io.BufferedReader;
import java.io.DataInputStream;
import java.io.DataOutputStream;
import java.io.EOFException;
import java.io.InputStreamReader;
import java.lang.reflect.Field;
import java.lang.reflect.Method;
import java.lang.reflect.Proxy;
import java.net.InetAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.time.Duration;
import java.util.ArrayList;
import java.util.Collections;
import java.util.Comparator;
import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicLong;
import java.util.concurrent.atomic.AtomicReference;

/**
 * Direct Root VirtualDisplay + Hardware H.264 Server for Tesla Apps Mode (Android 16 / SDK 36).
 *
 * Runs via:
 *   app_process64 -Djava.class.path=/data/adb/modules/tesla_aa_ksu/bin/VirtualDisplayServer.dex / VirtualDisplayServer [args]
 *
 * Wire protocol over 127.0.0.1:<port> (TCP_NODELAY):
 *   Server -> Daemon: [kind:u8, ts_us:u64 BE, len:u32 BE, payload:len]
 *     0x01 = SPS/PPS Annex-B config
 *     0x02 = IDR keyframe Annex-B
 *     0x03 = Delta P-frame Annex-B
 *     0x20 = JSON response or async event (UTF-8)
 *
 *   Daemon -> Server: [kind:u8, len:u32 BE, payload:len]
 *     0x10 = Multi-touch [action:u8, action_idx:u8, count:u8, (id:u8, x:u16 BE, y:u16 BE)*]
 *     0x11 = Keycode [code:u32 BE]
 *     0x12 = Request instant IDR sync frame (len=0)
 *     0x13 = Suspend/Resume encoder [u8: 0=resume, 1=pause]
 *     0x14 = Dynamic bitrate [u32 BE bps]
 *     0x15 = Control JSON (UTF-8)
 */
public class VirtualDisplayServer {
    private static final String PREFERRED_ENCODER = "c2.qti.avc.encoder";
    private static final String DISPLAY_NAME = "TeslaAppsDisplay";

    // Server -> Daemon packet kinds
    private static final int PKT_CONFIG = 0x01;
    private static final int PKT_KEYFRAME = 0x02;
    private static final int PKT_DELTA = 0x03;
    private static final int PKT_JSON = 0x20;

    // Daemon -> Server packet kinds
    private static final int CMD_TOUCH = 0x10;
    private static final int CMD_KEY = 0x11;
    private static final int CMD_SYNC_FRAME = 0x12;
    private static final int CMD_SUSPEND = 0x13;
    private static final int CMD_BITRATE = 0x14;
    private static final int CMD_JSON = 0x15;

    // Android 16 DisplayManager virtual display flags (verified live on SDK 36)
    private static final int VD_FLAG_PUBLIC = 0x1;
    private static final int VD_FLAG_SECURE = 0x4;
    private static final int VD_FLAG_OWN_CONTENT_ONLY = 0x8;
    private static final int VD_FLAG_SUPPORTS_TOUCH = 0x40;
    private static final int VD_FLAG_DESTROY_CONTENT_ON_REMOVAL = 0x100;
    private static final int VD_FLAG_TRUSTED = 0x400;
    private static final int VD_FLAG_OWN_DISPLAY_GROUP = 0x800;
    private static final int VD_FLAG_ALWAYS_UNLOCKED = 0x1000;
    private static final int VD_FLAG_OWN_FOCUS = 0x4000;
    private static final int VD_FLAG_STEAL_TOP_FOCUS_DISABLED = 0x10000;

    private static final int MAX_CTRL_PAYLOAD = 256 * 1024;
    // Android 16 Task.adjustForMinimalTaskDimensions() enforces:
    //   minPx = mDisplayContent.mMinSizeOfResizeableTaskDp (220) * (displayBaseDpi / 160.0f)
    // Using 100dpi for the VirtualDisplay base density lowers the hard freeform floor to 137px
    // (enabling compact 16:9 PiP windows down to ~246x138 with zero letterbox bars), while
    // WindowContainerTransaction.setDensityDpi(token, dpi) applies the user's real configured DPI
    // per-task so every app still renders at exact crisp user scale.
    private static final int BASE_DISPLAY_DPI = 100;

    private int port = 5278;
    private volatile int width = 968;
    private volatile int height = 704;
    private volatile int fps = 30;
    private volatile int bitrate = 2_500_000;
    private volatile int dpi = 175;
    private boolean selfTest = false;

    private Context sysCtx;
    private DisplayManager displayManager;
    private PowerManager powerManager;
    private Object inputManagerGlobal;
    private Method injectInputMethod;
    private Method setDisplayIdMotionMethod;
    private Method setDisplayIdKeyMethod;
    private Object windowManager;
    private Object activityTaskManager;
    private Object windowOrganizerController;
    private Method resizeTaskMethod;
    private Method getTaskBoundsMethod;
    private Method applyWctMethod;

    private Surface persistentSurface;
    private volatile MediaCodec encoder;
    private String activeCodecName = PREFERRED_ENCODER;
    private final Object codecLock = new Object();

    private VirtualDisplay virtualDisplay;
    private Object virtualDevice;
    private Object virtualDisplayCallback;
    private Object iDisplayManager;
    private int vdmAssociationId = -1;
    private boolean useVdm = false;
    private volatile int displayId = -1;
    private volatile int displayGroupId = -1;
    private PowerManager.WakeLock displayWakeLock;
    private SurfaceControl backdropLayer;

    private volatile byte[] cachedSpsPps;
    private final AtomicBoolean running = new AtomicBoolean(true);
    private final AtomicBoolean suspended = new AtomicBoolean(false);
    private final AtomicBoolean cleanupDone = new AtomicBoolean(false);

    private ServerSocket serverSocket;
    private volatile Socket activeClient;
    private volatile DataOutputStream clientOut;
    private final Object outLock = new Object();

    private long touchDownTime = 0L;

    // Self-test counters
    private final AtomicInteger stConfigCount = new AtomicInteger(0);
    private final AtomicInteger stIdrCount = new AtomicInteger(0);
    private final AtomicInteger stDeltaCount = new AtomicInteger(0);
    private final AtomicLong stTotalBytes = new AtomicLong(0);
    private final AtomicReference<String> stCodecProfile = new AtomicReference<>("");

    // Installed apps cache
    private volatile JSONArray cachedInstalledApps = null;
    private volatile long cachedInstalledAtMs = 0L;

    // Last pushed tasks JSON (to avoid redundant pushes)
    private volatile String lastPushedTasksJson = "";

    // Rate-limit per-task WCT.setDensityDpi() applications (taskId -> last applied uptimeMs)
    private final Map<Integer, Long> lastDpiApplyMs = new HashMap<>();

    private int displayBaseDpi() {
        return Math.min(dpi, BASE_DISPLAY_DPI);
    }

    public static void main(String[] args) {
        VirtualDisplayServer srv = new VirtualDisplayServer();
        if (!srv.parseArgs(args)) {
            System.exit(2);
            return;
        }
        Runtime.getRuntime().addShutdownHook(new Thread(srv::cleanup, "vd-shutdown"));
        try {
            if (srv.selfTest) {
                int rc = srv.runSelfTest();
                srv.cleanup();
                System.exit(rc);
            } else {
                srv.runServer();
                srv.cleanup();
                System.exit(0);
            }
        } catch (Throwable t) {
            logErr("Fatal error: " + t);
            t.printStackTrace(System.err);
            srv.cleanup();
            System.exit(1);
        }
    }

    private boolean parseArgs(String[] args) {
        for (int i = 0; i < args.length; i++) {
            String a = args[i];
            switch (a) {
                case "--port":
                    if (i + 1 >= args.length) return false;
                    port = clamp(parseIntOr(args[++i], 5278), 1024, 65535);
                    break;
                case "--width":
                    if (i + 1 >= args.length) return false;
                    width = alignEven(clamp(parseIntOr(args[++i], 968), 480, 1920));
                    break;
                case "--height":
                    if (i + 1 >= args.length) return false;
                    height = alignEven(clamp(parseIntOr(args[++i], 704), 320, 1200));
                    break;
                case "--fps":
                    if (i + 1 >= args.length) return false;
                    int rawFps = parseIntOr(args[++i], 30);
                    fps = rawFps <= 30 ? 30 : 60;
                    break;
                case "--bitrate":
                    if (i + 1 >= args.length) return false;
                    bitrate = clamp(parseIntOr(args[++i], 2_500_000), 500_000, 15_000_000);
                    break;
                case "--dpi":
                    if (i + 1 >= args.length) return false;
                    dpi = clamp(parseIntOr(args[++i], 175), 100, 320);
                    break;
                case "--self-test":
                    selfTest = true;
                    break;
                default:
                    logErr("Unknown arg: " + a);
                    return false;
            }
        }
        return true;
    }

    private static int parseIntOr(String s, int fallback) {
        try {
            return Integer.parseInt(s.trim());
        } catch (Throwable t) {
            return fallback;
        }
    }

    private static int clamp(int v, int lo, int hi) {
        return Math.max(lo, Math.min(hi, v));
    }

    private static int alignEven(int v) {
        return v & ~1;
    }

    private static void log(String msg) {
        System.err.println("[VirtualDisplayServer] " + msg);
    }

    private static void logErr(String msg) {
        System.err.println("[VirtualDisplayServer ERROR] " + msg);
    }

    private void initAndroidServices() throws Exception {
        if (Looper.getMainLooper() == null) {
            Looper.prepareMainLooper();
        }
        Class<?> atCls = Class.forName("android.app.ActivityThread");
        Object at = atCls.getMethod("systemMain").invoke(null);
        sysCtx = (Context) atCls.getMethod("getSystemContext").invoke(at);
        displayManager = (DisplayManager) sysCtx.getSystemService(Context.DISPLAY_SERVICE);
        powerManager = (PowerManager) sysCtx.getSystemService(Context.POWER_SERVICE);

        Class<?> imgCls = Class.forName("android.hardware.input.InputManagerGlobal");
        inputManagerGlobal = imgCls.getMethod("getInstance").invoke(null);
        injectInputMethod = imgCls.getMethod("injectInputEvent", InputEvent.class, int.class);
        setDisplayIdMotionMethod = MotionEvent.class.getMethod("setDisplayId", int.class);
        setDisplayIdKeyMethod = KeyEvent.class.getMethod("setDisplayId", int.class);

        Class<?> smCls = Class.forName("android.os.ServiceManager");
        Method getService = smCls.getMethod("getService", String.class);

        try {
            IBinder dmBinder = (IBinder) getService.invoke(null, "display");
            if (dmBinder != null) {
                Class<?> idmStub = Class.forName("android.hardware.display.IDisplayManager$Stub");
                iDisplayManager = idmStub.getMethod("asInterface", IBinder.class).invoke(null, dmBinder);
            }
        } catch (Throwable t) {
            log("IDisplayManager unavailable: " + t);
        }

        try {
            IBinder wmBinder = (IBinder) getService.invoke(null, "window");
            if (wmBinder != null) {
                Class<?> wmStub = Class.forName("android.view.IWindowManager$Stub");
                windowManager = wmStub.getMethod("asInterface", IBinder.class).invoke(null, wmBinder);
            }
        } catch (Throwable t) {
            log("IWindowManager unavailable: " + t);
        }

        try {
            IBinder atmBinder = (IBinder) getService.invoke(null, "activity_task");
            if (atmBinder != null) {
                Class<?> atmStub = Class.forName("android.app.IActivityTaskManager$Stub");
                activityTaskManager = atmStub.getMethod("asInterface", IBinder.class).invoke(null, atmBinder);
                try {
                    resizeTaskMethod = activityTaskManager.getClass().getMethod("resizeTask", int.class, Rect.class, int.class);
                } catch (Throwable t) {
                    log("IActivityTaskManager.resizeTask unavailable: " + t);
                }
                try {
                    getTaskBoundsMethod = activityTaskManager.getClass().getMethod("getTaskBounds", int.class);
                } catch (Throwable t) {
                    log("IActivityTaskManager.getTaskBounds unavailable: " + t);
                }
                try {
                    windowOrganizerController = activityTaskManager.getClass()
                        .getMethod("getWindowOrganizerController").invoke(activityTaskManager);
                    if (windowOrganizerController != null) {
                        Class<?> wctCls = Class.forName("android.window.WindowContainerTransaction");
                        applyWctMethod = windowOrganizerController.getClass()
                            .getMethod("applyTransaction", wctCls);
                    }
                } catch (Throwable t) {
                    log("IWindowOrganizerController unavailable: " + t);
                }
            }
        } catch (Throwable t) {
            log("IActivityTaskManager unavailable: " + t);
        }
    }

    private void initSurfaceAndEncoder() throws Exception {
        if (persistentSurface == null) {
            persistentSurface = MediaCodec.createPersistentInputSurface();
        }
        startEncoderLocked();
    }

    private void startEncoderLocked() throws Exception {
        synchronized (codecLock) {
            stopEncoderLocked();
            MediaCodec codec = null;
            try {
                codec = MediaCodec.createByCodecName(PREFERRED_ENCODER);
                activeCodecName = PREFERRED_ENCODER;
            } catch (Throwable t) {
                log("Preferred encoder " + PREFERRED_ENCODER + " unavailable (" + t + "), falling back to default video/avc");
                codec = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_VIDEO_AVC);
                activeCodecName = codec.getName();
            }

            boolean configured = false;
            try {
                MediaFormat fmt = buildVideoFormat(width, height, fps, bitrate, true);
                codec.configure(fmt, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE);
                configured = true;
            } catch (Throwable cbrErr) {
                log("CBR configure failed (" + cbrErr + "), retrying with default/VBR bitrate mode");
                try {
                    codec.reset();
                } catch (Throwable ignored) {}
                MediaFormat fmt = buildVideoFormat(width, height, fps, bitrate, false);
                codec.configure(fmt, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE);
                configured = true;
            }

            if (!configured) {
                codec.release();
                throw new IllegalStateException("Failed to configure H.264 encoder");
            }
            codec.setInputSurface(persistentSurface);
            codec.start();
            encoder = codec;
            log("Encoder started: " + activeCodecName + " " + width + "x" + height
                + " @" + fps + "fps bitrate=" + (bitrate / 1000) + "kbps");
        }
    }

    private MediaFormat buildVideoFormat(int w, int h, int targetFps, int targetBitrate, boolean useCbr) {
        MediaFormat fmt = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, w, h);
        fmt.setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface);
        fmt.setInteger(MediaFormat.KEY_BIT_RATE, targetBitrate);
        fmt.setInteger(MediaFormat.KEY_FRAME_RATE, targetFps);
        fmt.setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 2);
        fmt.setInteger(MediaFormat.KEY_PREPEND_HEADER_TO_SYNC_FRAMES, 1);
        fmt.setLong(MediaFormat.KEY_REPEAT_PREVIOUS_FRAME_AFTER, 250_000L);
        fmt.setFloat(MediaFormat.KEY_MAX_FPS_TO_ENCODER, (float) targetFps);
        fmt.setInteger(MediaFormat.KEY_PRIORITY, 0);
        if (useCbr) {
            fmt.setInteger(MediaFormat.KEY_BITRATE_MODE, MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CBR);
        }
        return fmt;
    }

    private void stopEncoderLocked() {
        MediaCodec c = encoder;
        encoder = null;
        if (c != null) {
            try { c.stop(); } catch (Throwable ignored) {}
            try { c.release(); } catch (Throwable ignored) {}
        }
    }

    private void maybePrepareVdmBeforeServices() {
        // Android 17 (SDK 37+) enables separate_timeouts by default, causing DisplayGroupAllocator
        // in LogicalDisplayMapper to return "" (group 0) for standalone virtual displays even when
        // VIRTUAL_DISPLAY_FLAG_OWN_DISPLAY_GROUP is set. Creating the display through
        // VirtualDeviceManager (without VD_FLAG_OWN_DISPLAY_GROUP) assigns a true independent
        // DisplayGroup (>= 1) so the Tesla display stays ON & unlocked when the phone screen turns off.
        if (Build.VERSION.SDK_INT < 37) {
            return;
        }
        int myUid = android.os.Process.myUid();
        if (myUid != 0 && myUid != 2000) {
            log("VDM mode skipped: unexpected uid=" + myUid);
            return;
        }
        try {
            int assocId = findShellAppStreamingAssociationId();
            if (assocId <= 0 && myUid == 0) {
                String createErr = runShellCmd(new String[]{
                    "cmd", "companiondevice", "associate",
                    "0", "com.android.shell", "02:00:00:00:00:AA",
                    "android.app.role.COMPANION_DEVICE_APP_STREAMING"
                }, 4000);
                if (createErr != null) {
                    log("CDM associate failed (" + createErr + ")");
                }
                assocId = findShellAppStreamingAssociationId();
            }
            if (assocId <= 0) {
                log("No com.android.shell APP_STREAMING CDM association found -> falling back to DisplayManager");
                return;
            }
            if (myUid == 0) {
                android.system.Os.setgid(2000);
                android.system.Os.setuid(2000);
            }
            vdmAssociationId = assocId;
            useVdm = true;
            log("Prepared VirtualDeviceManager mode (uid=" + android.os.Process.myUid() + ", assocId=" + assocId + ")");
        } catch (Throwable t) {
            log("VDM preparation failed (" + t + ") -> falling back to DisplayManager");
            useVdm = false;
        }
    }

    private static int findShellAppStreamingAssociationId() {
        java.lang.Process p = null;
        try {
            p = new ProcessBuilder("cmd", "companiondevice", "list", "0").start();
            try (BufferedReader br = new BufferedReader(new InputStreamReader(p.getInputStream(), StandardCharsets.UTF_8))) {
                String line;
                while ((line = br.readLine()) != null) {
                    if (line.contains("mPackageName='com.android.shell'")
                        && line.contains("mDeviceProfile='android.app.role.COMPANION_DEVICE_APP_STREAMING'")
                        && line.contains("mRevoked=false")) {
                        int idx = line.indexOf("mId=");
                        if (idx >= 0) {
                            int start = idx + 4;
                            int end = start;
                            while (end < line.length() && Character.isDigit(line.charAt(end))) end++;
                            if (end > start) {
                                return Integer.parseInt(line.substring(start, end));
                            }
                        }
                    }
                }
            }
            p.waitFor(2500, TimeUnit.MILLISECONDS);
        } catch (Throwable t) {
            log("findShellAppStreamingAssociationId error: " + t);
        } finally {
            if (p != null) {
                try { p.destroy(); } catch (Throwable ignored) {}
            }
        }
        return -1;
    }

    private static Object makeBinderStubProxy(final String ifaceName) throws Exception {
        Class<?> iface = Class.forName(ifaceName);
        final Binder binder = new Binder() {
            @Override
            protected boolean onTransact(int code, Parcel data, Parcel reply, int flags) throws RemoteException {
                if (code == INTERFACE_TRANSACTION) {
                    reply.writeString(ifaceName);
                    return true;
                }
                return true;
            }
        };
        return Proxy.newProxyInstance(
            iface.getClassLoader(),
            new Class<?>[]{iface},
            (proxy, method, args) -> {
                String n = method.getName();
                if ("asBinder".equals(n)) return binder;
                if ("toString".equals(n)) return "StubProxy(" + ifaceName + ")";
                if ("hashCode".equals(n)) return System.identityHashCode(proxy);
                if ("equals".equals(n)) return proxy == args[0];
                return null;
            }
        );
    }

    private void initVirtualDisplay() throws Exception {
        if (useVdm) {
            try {
                initVirtualDisplayViaVdm();
                return;
            } catch (Throwable t) {
                log("VDM createVirtualDisplay failed (" + t + "), falling back to DisplayManager");
                closeVirtualDeviceQuietly();
                useVdm = false;
            }
        }

        int baseFlags = VD_FLAG_PUBLIC
            | VD_FLAG_OWN_CONTENT_ONLY
            | VD_FLAG_SUPPORTS_TOUCH
            | VD_FLAG_DESTROY_CONTENT_ON_REMOVAL
            | VD_FLAG_TRUSTED
            | VD_FLAG_OWN_DISPLAY_GROUP
            | VD_FLAG_ALWAYS_UNLOCKED
            | VD_FLAG_OWN_FOCUS
            | VD_FLAG_STEAL_TOP_FOCUS_DISABLED;

        // Try with VIRTUAL_DISPLAY_FLAG_SECURE first (uid=0 has CAPTURE_SECURE_VIDEO_OUTPUT);
        // fall back cleanly to baseFlags if any ROM rejects it.
        VirtualDisplay vd = null;
        try {
            vd = createVirtualDisplayWithFlags(baseFlags | VD_FLAG_SECURE);
        } catch (Throwable t) {
            log("createVirtualDisplay with SECURE failed (" + t + "), retrying without SECURE");
        }
        if (vd == null) {
            vd = createVirtualDisplayWithFlags(baseFlags);
        }
        if (vd == null) {
            throw new RuntimeException("DisplayManager.createVirtualDisplay returned null");
        }
        virtualDisplay = vd;
        Display disp = vd.getDisplay();
        if (disp == null) {
            throw new RuntimeException("VirtualDisplay.getDisplay() is null");
        }
        displayId = disp.getDisplayId();
        displayGroupId = readDisplayGroupId(disp);
        log("VirtualDisplay created: id=" + displayId + " group=" + displayGroupId
            + " size=" + width + "x" + height + " baseDpi=" + displayBaseDpi() + " taskDpi=" + dpi);

        configureWindowManagerForDisplay(displayId);
        keepVirtualDisplayAwake();
    }

    private void initVirtualDisplayViaVdm() throws Exception {
        Class<?> smCls = Class.forName("android.os.ServiceManager");
        IBinder vdmBinder = (IBinder) smCls.getMethod("getService", String.class).invoke(null, "virtualdevice");
        if (vdmBinder == null) {
            throw new IllegalStateException("virtualdevice service binder is null");
        }
        Object vdm = Class.forName("android.companion.virtual.IVirtualDeviceManager$Stub")
            .getMethod("asInterface", IBinder.class).invoke(null, vdmBinder);

        Class<?> vpBuilderCls = Class.forName("android.companion.virtual.VirtualDeviceParams$Builder");
        Object vpb = vpBuilderCls.getDeclaredConstructor().newInstance();
        vpBuilderCls.getMethod("setName", String.class).invoke(vpb, "TeslaAppsVD");
        vpBuilderCls.getMethod("setLockState", int.class).invoke(vpb, 1); // LOCK_STATE_ALWAYS_UNLOCKED
        tryInvoke(vpb, "setScreenOffTimeout", new Class[]{Duration.class}, new Object[]{Duration.ofDays(365)});
        Object params = vpBuilderCls.getMethod("build").invoke(vpb);

        AttributionSource attr = new AttributionSource.Builder(android.os.Process.myUid())
            .setPackageName("com.android.shell").build();
        Method createVd = null;
        for (Method m : vdm.getClass().getMethods()) {
            if ("createVirtualDevice".equals(m.getName()) && m.getParameterCount() == 6) {
                createVd = m;
                break;
            }
        }
        if (createVd == null) {
            throw new NoSuchMethodException("IVirtualDeviceManager.createVirtualDevice");
        }
        Object actListener = makeBinderStubProxy("android.companion.virtual.IVirtualDeviceActivityListener");
        Object sfxListener = makeBinderStubProxy("android.companion.virtual.IVirtualDeviceSoundEffectListener");
        Object vd = createVd.invoke(vdm, new Binder(), attr, vdmAssociationId, params, actListener, sfxListener);
        if (vd == null) {
            throw new IllegalStateException("createVirtualDevice returned null");
        }
        virtualDevice = vd;
        tryInvoke(vd, "setShowPointerIcon", new Class[]{boolean.class}, new Object[]{Boolean.FALSE});

        // Omit VD_FLAG_OWN_DISPLAY_GROUP (0x800) intentionally on Android 17 so LogicalDisplayMapper
        // takes the isDeviceDisplayGroup branch and allocates a brand-new independent DisplayGroup (>= 1).
        int baseFlags = VD_FLAG_PUBLIC
            | VD_FLAG_OWN_CONTENT_ONLY
            | VD_FLAG_SUPPORTS_TOUCH
            | VD_FLAG_DESTROY_CONTENT_ON_REMOVAL
            | VD_FLAG_TRUSTED
            | VD_FLAG_ALWAYS_UNLOCKED
            | VD_FLAG_OWN_FOCUS
            | VD_FLAG_STEAL_TOP_FOCUS_DISABLED;

        Object cb = makeBinderStubProxy("android.hardware.display.IVirtualDisplayCallback");
        virtualDisplayCallback = cb;
        Method createDisp = null;
        for (Method m : vd.getClass().getMethods()) {
            if ("createVirtualDisplay".equals(m.getName())) {
                createDisp = m;
                break;
            }
        }
        if (createDisp == null) {
            throw new NoSuchMethodException("IVirtualDevice.createVirtualDisplay");
        }

        int createdId = -1;
        try {
            VirtualDisplayConfig cfgSec = buildVirtualDisplayConfig(baseFlags | VD_FLAG_SECURE);
            createdId = (Integer) createDisp.invoke(vd, cfgSec, cb);
        } catch (Throwable t) {
            Throwable cause = t.getCause() != null ? t.getCause() : t;
            log("VDM createVirtualDisplay with SECURE skipped (" + cause.getClass().getSimpleName() + "), retrying without SECURE");
        }
        if (createdId <= 0) {
            VirtualDisplayConfig cfg = buildVirtualDisplayConfig(baseFlags);
            createdId = (Integer) createDisp.invoke(vd, cfg, cb);
        }
        if (createdId <= 0) {
            throw new IllegalStateException("IVirtualDevice.createVirtualDisplay returned " + createdId);
        }
        displayId = createdId;
        tryInvoke(vd, "setDisplayImePolicy", new Class[]{int.class, int.class}, new Object[]{displayId, 0});
        displayGroupId = readDisplayGroupIdById(displayId);
        log("VirtualDisplay created via VDM: id=" + displayId + " group=" + displayGroupId
            + " size=" + width + "x" + height + " baseDpi=" + displayBaseDpi() + " taskDpi=" + dpi);

        configureWindowManagerForDisplay(displayId);
        keepVirtualDisplayAwake();
    }

    private VirtualDisplayConfig buildVirtualDisplayConfig(int flags) {
        VirtualDisplayConfig.Builder b = new VirtualDisplayConfig.Builder(DISPLAY_NAME, width, height, displayBaseDpi());
        b.setFlags(flags);
        b.setSurface(persistentSurface);
        try {
            b.setRequestedRefreshRate((float) fps);
        } catch (Throwable t) {
            log("setRequestedRefreshRate skipped: " + t);
        }
        tryInvoke(b, "setIgnoreActivitySizeRestrictions", new Class[]{boolean.class}, new Object[]{Boolean.TRUE});
        tryInvoke(b, "setHomeSupported", new Class[]{boolean.class}, new Object[]{Boolean.FALSE});
        return b.build();
    }

    private int readDisplayGroupIdById(int id) {
        try {
            Class<?> dmgCls = Class.forName("android.hardware.display.DisplayManagerGlobal");
            Object dmg = dmgCls.getMethod("getInstance").invoke(null);
            Object di = dmgCls.getMethod("getDisplayInfo", int.class).invoke(dmg, id);
            if (di != null) {
                return di.getClass().getField("displayGroupId").getInt(di);
            }
        } catch (Throwable t) {
            log("readDisplayGroupIdById error: " + t);
        }
        Display d = displayManager != null ? displayManager.getDisplay(id) : null;
        return d != null ? readDisplayGroupId(d) : -1;
    }

    private void closeVirtualDeviceQuietly() {
        Object vd = virtualDevice;
        virtualDevice = null;
        virtualDisplayCallback = null;
        if (vd != null) {
            try {
                vd.getClass().getMethod("close").invoke(vd);
            } catch (Throwable ignored) {}
        }
    }

    private VirtualDisplay createVirtualDisplayWithFlags(int flags) throws Exception {
        VirtualDisplayConfig.Builder b = new VirtualDisplayConfig.Builder(DISPLAY_NAME, width, height, displayBaseDpi());
        b.setFlags(flags);
        b.setSurface(persistentSurface);
        try {
            b.setRequestedRefreshRate((float) fps);
        } catch (Throwable t) {
            log("setRequestedRefreshRate skipped: " + t);
        }
        tryInvoke(b, "setIgnoreActivitySizeRestrictions", new Class[]{boolean.class}, new Object[]{Boolean.TRUE});
        tryInvoke(b, "setHomeSupported", new Class[]{boolean.class}, new Object[]{Boolean.FALSE});
        VirtualDisplayConfig cfg = b.build();

        try {
            VirtualDisplay vd = displayManager.createVirtualDisplay(cfg);
            if (vd != null) return vd;
        } catch (Throwable t) {
            log("DisplayManager.createVirtualDisplay(config) failed (" + t + "), trying DisplayManagerGlobal");
        }
        Class<?> dmgCls = Class.forName("android.hardware.display.DisplayManagerGlobal");
        Object dmg = dmgCls.getMethod("getInstance").invoke(null);
        Method m = dmgCls.getMethod(
            "createVirtualDisplay",
            Context.class,
            Class.forName("android.media.projection.MediaProjection"),
            VirtualDisplayConfig.class,
            VirtualDisplay.Callback.class,
            java.util.concurrent.Executor.class
        );
        return (VirtualDisplay) m.invoke(dmg, sysCtx, null, cfg, null, null);
    }

    private int readDisplayGroupId(Display disp) {
        try {
            Class<?> diCls = Class.forName("android.view.DisplayInfo");
            Object di = diCls.getDeclaredConstructor().newInstance();
            Method getDi = Display.class.getMethod("getDisplayInfo", diCls);
            getDi.invoke(disp, di);
            Field f = diCls.getField("displayGroupId");
            return f.getInt(di);
        } catch (Throwable t) {
            log("Could not read displayGroupId: " + t);
            return -1;
        }
    }

    private void configureWindowManagerForDisplay(int id) {
        if (windowManager == null || id <= 0) return;
        tryInvoke(windowManager, "setDisplayImePolicy",
            new Class[]{int.class, int.class}, new Object[]{id, 0}); // DISPLAY_IME_POLICY_LOCAL
        tryInvoke(windowManager, "freezeDisplayRotation",
            new Class[]{int.class, int.class, String.class}, new Object[]{id, 0, "TeslaApps"});
        tryInvoke(windowManager, "setFixedToUserRotation",
            new Class[]{int.class, int.class}, new Object[]{id, 2}); // FIXED_TO_USER_ROTATION_ENABLED
        tryInvoke(windowManager, "setIgnoreOrientationRequest",
            new Class[]{int.class, boolean.class}, new Object[]{id, Boolean.TRUE});
        tryInvoke(windowManager, "setShouldShowSystemDecors",
            new Class[]{int.class, boolean.class}, new Object[]{id, Boolean.FALSE});
        // Enable per-display FREEFORM capability strictly on our VirtualDisplay so floating PiP
        // windows can be moved pixel-accurately in SurfaceFlinger via IActivityTaskManager.resizeTask()
        // without touching global phone settings or Display 0.
        tryInvoke(windowManager, "setWindowingMode",
            new Class[]{int.class, int.class}, new Object[]{id, 5}); // WINDOWING_MODE_FREEFORM
    }

    @SuppressWarnings("deprecation")
    private void keepVirtualDisplayAwake() {
        if (virtualDevice != null) {
            try {
                virtualDevice.getClass().getMethod("wakeUp").invoke(virtualDevice);
                log("Woke VirtualDevice display (displayId=" + displayId + ", group=" + displayGroupId + ")");
            } catch (Throwable t) {
                log("VirtualDevice.wakeUp skipped: " + t);
            }
        }
        if (powerManager == null) return;
        // Wake ONLY our independent display group (never Display 0!)
        if (displayGroupId > 0) {
            try {
                Method wakeUp = PowerManager.class.getMethod(
                    "wakeUp", long.class, int.class, String.class, int.class);
                wakeUp.invoke(powerManager, SystemClock.uptimeMillis(), 2 /* WAKE_REASON_APPLICATION */,
                    "TeslaApps", displayGroupId);
                log("Woke virtual displayGroupId=" + displayGroupId);
            } catch (Throwable t) {
                log("PowerManager.wakeUp(group) skipped: " + t);
            }
        }
        // Hold per-display SCREEN_BRIGHT_WAKE_LOCK scoped strictly to our virtual displayId
        // (without ACQUIRE_CAUSES_WAKEUP so Display 0 stays undisturbed).
        if (displayId > 0) {
            try {
                Method newWl = PowerManager.class.getMethod("newWakeLock", int.class, String.class, int.class);
                PowerManager.WakeLock wl = (PowerManager.WakeLock) newWl.invoke(
                    powerManager, PowerManager.SCREEN_BRIGHT_WAKE_LOCK, "TeslaApps:Display", displayId);
                wl.setReferenceCounted(false);
                wl.acquire();
                displayWakeLock = wl;
                log("Acquired per-display wake lock for displayId=" + displayId);
            } catch (Throwable t) {
                log("Per-display WakeLock skipped: " + t);
            }
        }
    }

    private static void tryInvoke(Object target, String name, Class<?>[] paramTypes, Object[] args) {
        try {
            Method m = target.getClass().getMethod(name, paramTypes);
            m.invoke(target, args);
        } catch (Throwable t) {
            Throwable cause = t.getCause() != null ? t.getCause() : t;
            log("Optional call " + name + " skipped: " + cause.getClass().getSimpleName() + ": " + cause.getMessage());
        }
    }

    private void requestSyncFrame() {
        synchronized (codecLock) {
            MediaCodec c = encoder;
            if (c == null) return;
            try {
                Bundle b = new Bundle();
                b.putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0);
                c.setParameters(b);
            } catch (Throwable t) {
                log("requestSyncFrame error: " + t);
            }
        }
    }

    private void setSuspended(boolean pause) {
        suspended.set(pause);
        synchronized (codecLock) {
            MediaCodec c = encoder;
            if (c == null) return;
            try {
                Bundle b = new Bundle();
                b.putInt(MediaCodec.PARAMETER_KEY_SUSPEND, pause ? 1 : 0);
                c.setParameters(b);
                if (!pause) {
                    Bundle sync = new Bundle();
                    sync.putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0);
                    c.setParameters(sync);
                }
                log("Encoder " + (pause ? "suspended (idle)" : "resumed"));
            } catch (Throwable t) {
                log("setSuspended error: " + t);
            }
        }
    }

    private void setBitrate(int newBps) {
        int clamped = clamp(newBps, 500_000, 15_000_000);
        bitrate = clamped;
        synchronized (codecLock) {
            MediaCodec c = encoder;
            if (c == null) return;
            try {
                Bundle b = new Bundle();
                b.putInt(MediaCodec.PARAMETER_KEY_VIDEO_BITRATE, clamped);
                c.setParameters(b);
                log("Updated encoder bitrate=" + (clamped / 1000) + "kbps");
            } catch (Throwable t) {
                log("setBitrate error: " + t);
            }
        }
    }

    private void resizeDisplay(int newW, int newH, int newDpi) throws Exception {
        int w = alignEven(clamp(newW, 480, 1920));
        int h = alignEven(clamp(newH, 320, 1200));
        int d = clamp(newDpi, 100, 320);
        if (w == width && h == height && d == dpi) return;
        width = w;
        height = h;
        dpi = d;
        cachedSpsPps = null;
        synchronized (codecLock) {
            startEncoderLocked();
            if (virtualDisplay != null) {
                virtualDisplay.resize(width, height, displayBaseDpi());
            } else if (iDisplayManager != null && virtualDisplayCallback != null) {
                try {
                    Class<?> cbCls = Class.forName("android.hardware.display.IVirtualDisplayCallback");
                    iDisplayManager.getClass()
                        .getMethod("resizeVirtualDisplay", cbCls, int.class, int.class, int.class)
                        .invoke(iDisplayManager, virtualDisplayCallback, width, height, displayBaseDpi());
                } catch (Throwable t) {
                    log("IDisplayManager.resizeVirtualDisplay failed: " + t);
                }
            }
            if (backdropLayer != null) {
                try {
                    SurfaceControl.Transaction tx = new SurfaceControl.Transaction();
                    try {
                        tx.setCrop(backdropLayer, new Rect(0, 0, width, height));
                        tx.apply();
                    } finally {
                        tx.close();
                    }
                } catch (Throwable ignored) {}
            }
        }
        synchronized (lastDpiApplyMs) {
            lastDpiApplyMs.clear();
        }
        applyUserDpiToAllDisplayTasks();
        log("Resized virtual display #" + displayId + " to " + width + "x" + height
            + " baseDpi=" + displayBaseDpi() + " taskDpi=" + dpi);
    }

    private void startEncoderDrainThread() {
        Thread t = new Thread(this::encoderDrainLoop, "vd-encoder-drain");
        t.setDaemon(true);
        t.start();
    }

    private void encoderDrainLoop() {
        MediaCodec.BufferInfo info = new MediaCodec.BufferInfo();
        while (running.get()) {
            MediaCodec c = encoder;
            if (c == null) {
                SystemClock.sleep(20);
                continue;
            }
            int idx;
            try {
                idx = c.dequeueOutputBuffer(info, 50_000L);
            } catch (IllegalStateException e) {
                if (!running.get()) break;
                SystemClock.sleep(25);
                continue;
            } catch (Throwable t) {
                if (!running.get()) break;
                log("dequeueOutputBuffer error: " + t);
                SystemClock.sleep(50);
                continue;
            }

            if (idx == MediaCodec.INFO_TRY_AGAIN_LATER) {
                continue;
            }
            if (idx == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED) {
                try {
                    MediaFormat outFmt = c.getOutputFormat();
                    ByteBuffer csd0 = outFmt.getByteBuffer("csd-0");
                    ByteBuffer csd1 = outFmt.getByteBuffer("csd-1");
                    byte[] merged = mergeCsd(csd0, csd1);
                    if (merged != null && merged.length > 0) {
                        cachedSpsPps = merged;
                        stConfigCount.incrementAndGet();
                        stTotalBytes.addAndGet(merged.length);
                        extractProfileForSelfTest(merged);
                        sendVideoFrame(PKT_CONFIG, System.nanoTime() / 1000L, merged);
                    }
                } catch (Throwable t) {
                    log("INFO_OUTPUT_FORMAT_CHANGED handling err: " + t);
                }
                continue;
            }
            if (idx < 0) continue;

            try {
                ByteBuffer buf = c.getOutputBuffer(idx);
                if (buf != null && info.size > 0) {
                    buf.position(info.offset);
                    buf.limit(info.offset + info.size);
                    byte[] data = new byte[info.size];
                    buf.get(data);
                    long tsUs = info.presentationTimeUs > 0 ? info.presentationTimeUs : (System.nanoTime() / 1000L);

                    boolean isConfig = (info.flags & MediaCodec.BUFFER_FLAG_CODEC_CONFIG) != 0;
                    boolean isKey = (info.flags & MediaCodec.BUFFER_FLAG_KEY_FRAME) != 0;

                    if (isConfig) {
                        cachedSpsPps = data;
                        stConfigCount.incrementAndGet();
                        stTotalBytes.addAndGet(data.length);
                        extractProfileForSelfTest(data);
                        sendVideoFrame(PKT_CONFIG, tsUs, data);
                    } else if (isKey) {
                        byte[] out = data;
                        byte[] cfg = cachedSpsPps;
                        if (cfg != null && cfg.length > 0 && !containsSpsNal(data)) {
                            out = new byte[cfg.length + data.length];
                            System.arraycopy(cfg, 0, out, 0, cfg.length);
                            System.arraycopy(data, 0, out, cfg.length, data.length);
                        }
                        stIdrCount.incrementAndGet();
                        stTotalBytes.addAndGet(out.length);
                        sendVideoFrame(PKT_KEYFRAME, tsUs, out);
                    } else {
                        stDeltaCount.incrementAndGet();
                        stTotalBytes.addAndGet(data.length);
                        sendVideoFrame(PKT_DELTA, tsUs, data);
                    }
                }
            } catch (Throwable t) {
                if (running.get()) {
                    log("Output buffer error: " + t);
                }
            } finally {
                try {
                    c.releaseOutputBuffer(idx, false);
                } catch (Throwable ignored) {}
            }
        }
    }

    private static byte[] mergeCsd(ByteBuffer csd0, ByteBuffer csd1) {
        int n0 = csd0 != null ? csd0.remaining() : 0;
        int n1 = csd1 != null ? csd1.remaining() : 0;
        if (n0 + n1 == 0) return null;
        byte[] out = new byte[n0 + n1];
        if (n0 > 0) {
            ByteBuffer d = csd0.duplicate();
            d.get(out, 0, n0);
        }
        if (n1 > 0) {
            ByteBuffer d = csd1.duplicate();
            d.get(out, n0, n1);
        }
        return out;
    }

    private static boolean containsSpsNal(byte[] data) {
        int len = data.length;
        for (int i = 0; i + 4 < len; i++) {
            if (data[i] == 0 && data[i + 1] == 0) {
                int nalIdx = -1;
                if (data[i + 2] == 1) nalIdx = i + 3;
                else if (data[i + 2] == 0 && i + 4 < len && data[i + 3] == 1) nalIdx = i + 4;
                if (nalIdx >= 0 && nalIdx < len && (data[nalIdx] & 0x1F) == 7) {
                    return true;
                }
            }
        }
        return false;
    }

    private void extractProfileForSelfTest(byte[] data) {
        if (!stCodecProfile.get().isEmpty()) return;
        for (int i = 0; i + 7 < data.length; i++) {
            if (data[i] == 0 && data[i + 1] == 0) {
                int nalIdx = -1;
                if (data[i + 2] == 1) nalIdx = i + 3;
                else if (data[i + 2] == 0 && data[i + 3] == 1) nalIdx = i + 4;
                if (nalIdx >= 0 && nalIdx + 3 < data.length && (data[nalIdx] & 0x1F) == 7) {
                    stCodecProfile.set(String.format(Locale.US, "avc1.%02X%02X%02X",
                        data[nalIdx + 1] & 0xFF, data[nalIdx + 2] & 0xFF, data[nalIdx + 3] & 0xFF));
                    return;
                }
            }
        }
    }

    private void sendVideoFrame(int kind, long tsUs, byte[] payload) {
        DataOutputStream out = clientOut;
        if (out == null || payload == null) return;
        synchronized (outLock) {
            out = clientOut;
            if (out == null) return;
            try {
                out.writeByte(kind);
                out.writeLong(tsUs);
                out.writeInt(payload.length);
                out.write(payload);
                out.flush();
            } catch (Throwable t) {
                closeActiveClient();
            }
        }
    }

    private void sendJsonPacket(JSONObject obj) {
        DataOutputStream out = clientOut;
        if (out == null || obj == null) return;
        byte[] payload = obj.toString().getBytes(StandardCharsets.UTF_8);
        synchronized (outLock) {
            out = clientOut;
            if (out == null) return;
            try {
                out.writeByte(PKT_JSON);
                out.writeLong(System.nanoTime() / 1000L);
                out.writeInt(payload.length);
                out.write(payload);
                out.flush();
            } catch (Throwable t) {
                closeActiveClient();
            }
        }
    }

    private void closeActiveClient() {
        Socket s = activeClient;
        activeClient = null;
        clientOut = null;
        if (s != null) {
            try { s.close(); } catch (Throwable ignored) {}
        }
    }

    /**
     * Attach a bottom-most dark SurfaceControl color layer directly to our VirtualDisplay's
     * layerStack via SurfaceFlinger (bypassing WindowManager UID checks).
     *
     * Benefits:
     * 1. Immediately forces SurfaceFlinger to composite a real frame -> c2.qti.avc.encoder emits
     *    SPS/PPS + first IDR within ~50ms even with 0 apps open.
     * 2. Primes KEY_REPEAT_PREVIOUS_FRAME_AFTER so requestSyncFrame() always flushes cleanly.
     * 3. Provides a clean dark backdrop underneath apps (layer -10000) when the last app closes.
     */
    private void primeEncoderFrame() {
        if (displayId <= 0) return;
        try {
            SurfaceControl.Builder b = new SurfaceControl.Builder()
                .setName("TeslaAppsBackdrop")
                .setOpaque(true);
            tryInvoke(b, "setColorLayer", new Class[0], new Object[0]);
            SurfaceControl sc = b.build();

            SurfaceControl.Transaction tx = new SurfaceControl.Transaction();
            try {
                tryInvoke(tx, "setLayerStack", new Class[]{SurfaceControl.class, int.class},
                    new Object[]{sc, displayId});
                tryInvoke(tx, "setColor", new Class[]{SurfaceControl.class, float[].class},
                    new Object[]{sc, new float[]{0.02f, 0.027f, 0.047f}});
                tx.setCrop(sc, new Rect(0, 0, width, height));
                tx.setLayer(sc, -10000);
                tx.setAlpha(sc, 1.0f);
                tryInvoke(tx, "show", new Class[]{SurfaceControl.class}, new Object[]{sc});
                tx.apply();
            } finally {
                tx.close();
            }
            backdropLayer = sc;
            log("Attached SurfaceControl dark backdrop on layerStack=" + displayId);
        } catch (Throwable t) {
            log("SurfaceControl backdrop skipped: " + t);
        }

        requestSyncFrame();
        long deadline = SystemClock.uptimeMillis() + 1000L;
        while (SystemClock.uptimeMillis() < deadline) {
            if (stIdrCount.get() > 0 && stTotalBytes.get() > 0) {
                break;
            }
            SystemClock.sleep(30);
        }
    }

    private int runSelfTest() throws Exception {
        maybePrepareVdmBeforeServices();
        initAndroidServices();
        Display disp0 = displayManager.getDisplay(Display.DEFAULT_DISPLAY);
        int state0Before = disp0 != null ? disp0.getState() : -1;

        initSurfaceAndEncoder();
        initVirtualDisplay();
        startEncoderDrainThread();
        primeEncoderFrame();

        // Also test PackageManager launcher query & task inspection (read-only).
        JSONArray installed = queryInstalledApps(true);
        JSONArray tasks = queryDisplayTasks();
        int state0After = disp0 != null ? disp0.getState() : -1;
        int vdState = -1;
        if (virtualDisplay != null && virtualDisplay.getDisplay() != null) {
            vdState = virtualDisplay.getDisplay().getState();
        } else if (displayId > 0 && displayManager != null) {
            Display d = displayManager.getDisplay(displayId);
            if (d != null) vdState = d.getState();
        }

        running.set(false);
        String pipApi = (resizeTaskMethod != null ? "resize" : "none")
            + "+" + (applyWctMethod != null ? "wct" : "none");
        System.out.println("SELF_TEST_RESULT "
            + "codec=" + activeCodecName
            + " profile=" + (stCodecProfile.get().isEmpty() ? "unknown" : stCodecProfile.get())
            + " displayId=" + displayId
            + " displayGroupId=" + displayGroupId
            + " vdState=" + vdState
            + " disp0Before=" + state0Before
            + " disp0After=" + state0After
            + " size=" + width + "x" + height
            + " dpi=" + dpi
            + " baseDpi=" + displayBaseDpi()
            + " cfgPkts=" + stConfigCount.get()
            + " idrPkts=" + stIdrCount.get()
            + " deltaPkts=" + stDeltaCount.get()
            + " totalBytes=" + stTotalBytes.get()
            + " installedApps=" + installed.length()
            + " openTasks=" + tasks.length()
            + " pipApi=" + pipApi);

        boolean ok = displayId > 0 && encoder != null && installed.length() > 0
            && stTotalBytes.get() > 0 && stIdrCount.get() > 0;
        return ok ? 0 : 1;
    }

    private void runServer() throws Exception {
        maybePrepareVdmBeforeServices();
        initAndroidServices();
        initSurfaceAndEncoder();
        initVirtualDisplay();
        startEncoderDrainThread();
        primeEncoderFrame();
        startTaskWatcherThread();

        serverSocket = new ServerSocket(port, 4, InetAddress.getByName("127.0.0.1"));
        serverSocket.setReuseAddress(true);
        log("Listening on 127.0.0.1:" + port + " (displayId=" + displayId + ")");
        // Signal readiness on stdout for parent supervisor
        System.out.println("READY display_id=" + displayId + " port=" + port
            + " width=" + width + " height=" + height + " dpi=" + dpi + " codec=" + activeCodecName);
        System.out.flush();

        // Single-client server: exit cleanly when daemon disconnects so parent supervisor controls lifecycle.
        Socket client = serverSocket.accept();
        client.setTcpNoDelay(true);
        activeClient = client;
        clientOut = new DataOutputStream(new BufferedOutputStream(client.getOutputStream(), 65536));
        log("Daemon connected from " + client.getRemoteSocketAddress());

        // Send ready event + cached SPS/PPS + request fresh IDR immediately.
        JSONObject ready = new JSONObject();
        ready.put("event", "ready");
        ready.put("display_id", displayId);
        ready.put("width", width);
        ready.put("height", height);
        ready.put("dpi", dpi);
        ready.put("fps", fps);
        ready.put("bitrate", bitrate);
        ready.put("codec", activeCodecName);
        sendJsonPacket(ready);

        byte[] spsPps = cachedSpsPps;
        if (spsPps != null && spsPps.length > 0) {
            sendVideoFrame(PKT_CONFIG, System.nanoTime() / 1000L, spsPps);
        }
        requestSyncFrame();

        // Push initial task list
        pushTasksIfChanged(true);

        DataInputStream in = new DataInputStream(new BufferedInputStream(client.getInputStream(), 16384));
        try {
            while (running.get()) {
                int kind = in.readUnsignedByte();
                int len = in.readInt();
                if (len < 0 || len > MAX_CTRL_PAYLOAD) {
                    logErr("Invalid control packet len=" + len + " kind=" + kind);
                    break;
                }
                byte[] payload = len > 0 ? new byte[len] : new byte[0];
                if (len > 0) {
                    in.readFully(payload);
                }
                handleDaemonCommand(kind, payload);
            }
        } catch (EOFException eof) {
            log("Daemon closed TCP connection -> exiting cleanly");
        } catch (Throwable t) {
            if (running.get()) {
                log("Client loop ended: " + t);
            }
        } finally {
            running.set(false);
            closeActiveClient();
        }
    }

    private void startTaskWatcherThread() {
        Thread t = new Thread(() -> {
            while (running.get()) {
                SystemClock.sleep(800);
                if (!running.get()) break;
                if (clientOut == null) continue;
                try {
                    pushTasksIfChanged(false);
                } catch (Throwable ignored) {}
            }
        }, "vd-task-watch");
        t.setDaemon(true);
        t.start();
    }

    private void pushTasksIfChanged(boolean force) {
        try {
            JSONArray apps = queryDisplayTasks();
            String sig = apps.toString();
            if (force || !sig.equals(lastPushedTasksJson)) {
                lastPushedTasksJson = sig;
                JSONObject ev = new JSONObject();
                ev.put("event", "tasks");
                ev.put("display_id", displayId);
                ev.put("apps", apps);
                sendJsonPacket(ev);
            }
        } catch (Throwable t) {
            log("pushTasksIfChanged error: " + t);
        }
    }

    private void handleDaemonCommand(int kind, byte[] payload) {
        switch (kind) {
            case CMD_TOUCH:
                handleTouch(payload);
                break;
            case CMD_KEY:
                if (payload.length >= 4) {
                    int code = ((payload[0] & 0xFF) << 24)
                        | ((payload[1] & 0xFF) << 16)
                        | ((payload[2] & 0xFF) << 8)
                        | (payload[3] & 0xFF);
                    injectKeycode(code);
                }
                break;
            case CMD_SYNC_FRAME:
                requestSyncFrame();
                break;
            case CMD_SUSPEND:
                if (payload.length >= 1) {
                    setSuspended(payload[0] != 0);
                }
                break;
            case CMD_BITRATE:
                if (payload.length >= 4) {
                    int bps = ((payload[0] & 0xFF) << 24)
                        | ((payload[1] & 0xFF) << 16)
                        | ((payload[2] & 0xFF) << 8)
                        | (payload[3] & 0xFF);
                    setBitrate(bps);
                }
                break;
            case CMD_JSON:
                handleJsonCommand(new String(payload, StandardCharsets.UTF_8));
                break;
            default:
                log("Ignoring unknown cmd kind=0x" + Integer.toHexString(kind));
                break;
        }
    }

    private void handleTouch(byte[] p) {
        if (displayId <= 0 || p.length < 3) return;
        int action = p[0] & 0xFF;
        int actionIdx = p[1] & 0xFF;
        int count = p[2] & 0xFF;
        if (count == 0 || count > 10 || actionIdx >= count || p.length < 3 + count * 5) {
            return;
        }

        long now = SystemClock.uptimeMillis();
        int androidAction;
        switch (action) {
            case 0: // DOWN
                touchDownTime = now;
                androidAction = MotionEvent.ACTION_DOWN;
                break;
            case 1: // UP
                androidAction = MotionEvent.ACTION_UP;
                break;
            case 2: // MOVE
                androidAction = MotionEvent.ACTION_MOVE;
                break;
            case 3: // CANCEL
                androidAction = MotionEvent.ACTION_CANCEL;
                break;
            case 5: // POINTER_DOWN
                androidAction = MotionEvent.ACTION_POINTER_DOWN | (actionIdx << MotionEvent.ACTION_POINTER_INDEX_SHIFT);
                break;
            case 6: // POINTER_UP
                androidAction = MotionEvent.ACTION_POINTER_UP | (actionIdx << MotionEvent.ACTION_POINTER_INDEX_SHIFT);
                break;
            default:
                return;
        }
        if (touchDownTime <= 0) touchDownTime = now;

        MotionEvent.PointerProperties[] props = new MotionEvent.PointerProperties[count];
        MotionEvent.PointerCoords[] coords = new MotionEvent.PointerCoords[count];
        int maxX = Math.max(0, width - 1);
        int maxY = Math.max(0, height - 1);
        int off = 3;
        for (int i = 0; i < count; i++) {
            int id = p[off++] & 0xFF;
            int x = ((p[off++] & 0xFF) << 8) | (p[off++] & 0xFF);
            int y = ((p[off++] & 0xFF) << 8) | (p[off++] & 0xFF);
            if (x > maxX) x = maxX;
            if (y > maxY) y = maxY;

            MotionEvent.PointerProperties pp = new MotionEvent.PointerProperties();
            pp.id = id;
            pp.toolType = MotionEvent.TOOL_TYPE_FINGER;
            props[i] = pp;

            MotionEvent.PointerCoords pc = new MotionEvent.PointerCoords();
            pc.x = (float) x;
            pc.y = (float) y;
            boolean releasing = (action == 1 || action == 3 || (action == 6 && i == actionIdx));
            pc.pressure = releasing ? 0.0f : 1.0f;
            pc.size = 1.0f;
            coords[i] = pc;
        }

        MotionEvent ev = null;
        try {
            ev = MotionEvent.obtain(
                touchDownTime,
                now,
                androidAction,
                count,
                props,
                coords,
                0,
                0,
                1.0f,
                1.0f,
                0,
                0,
                InputDevice.SOURCE_TOUCHSCREEN,
                0
            );
            setDisplayIdMotionMethod.invoke(ev, displayId);
            injectInputMethod.invoke(inputManagerGlobal, ev, 0 /* INJECT_INPUT_EVENT_MODE_ASYNC */);
        } catch (Throwable t) {
            log("Touch inject error: " + t);
        } finally {
            if (ev != null) ev.recycle();
        }
    }

    private void injectKeycode(int keycode) {
        if (displayId <= 0) return;
        try {
            long now = SystemClock.uptimeMillis();
            KeyEvent down = new KeyEvent(
                now, now, KeyEvent.ACTION_DOWN, keycode, 0, 0,
                KeyCharacterMap.VIRTUAL_KEYBOARD, 0, 0, InputDevice.SOURCE_KEYBOARD
            );
            setDisplayIdKeyMethod.invoke(down, displayId);
            injectInputMethod.invoke(inputManagerGlobal, down, 0);

            KeyEvent up = new KeyEvent(
                now, now + 15L, KeyEvent.ACTION_UP, keycode, 0, 0,
                KeyCharacterMap.VIRTUAL_KEYBOARD, 0, 0, InputDevice.SOURCE_KEYBOARD
            );
            setDisplayIdKeyMethod.invoke(up, displayId);
            injectInputMethod.invoke(inputManagerGlobal, up, 0);
        } catch (Throwable t) {
            log("Key inject error (code=" + keycode + "): " + t);
        }
    }

    private void handleJsonCommand(String raw) {
        JSONObject req;
        try {
            req = new JSONObject(raw);
        } catch (Throwable t) {
            logErr("Malformed JSON cmd: " + t);
            return;
        }
        long id = req.optLong("id", 0L);
        String cmd = req.optString("cmd", "");
        JSONObject resp = new JSONObject();
        try {
            resp.put("id", id);
            switch (cmd) {
                case "launch": {
                    String comp = req.optString("component", "");
                    if (!isValidComponent(comp)) {
                        resp.put("ok", false);
                        resp.put("error", "Invalid component");
                    } else {
                        String err = launchComponentOnDisplay(comp);
                        resp.put("ok", err == null);
                        if (err != null) resp.put("error", err);
                        else {
                            requestSyncFrame();
                            pushTasksIfChanged(true);
                        }
                    }
                    break;
                }
                case "focus": {
                    String comp = req.optString("component", "");
                    int taskId = req.optInt("task_id", -1);
                    String err = focusTaskOrComponent(taskId, comp);
                    resp.put("ok", err == null);
                    if (err != null) resp.put("error", err);
                    else {
                        requestSyncFrame();
                        pushTasksIfChanged(true);
                    }
                    break;
                }
                case "minimize": {
                    int taskId = req.optInt("task_id", -1);
                    if (taskId > 0) {
                        String err = minimizeFloatingTask(taskId);
                        resp.put("ok", err == null);
                        if (err != null) {
                            resp.put("error", err);
                        } else {
                            requestSyncFrame();
                            pushTasksIfChanged(true);
                        }
                    } else {
                        // Apps Mode uses the browser HTML launcher overlay for Home/Minimize,
                        // keeping open tasks alive in the dock with zero extra launcher APK.
                        resp.put("ok", true);
                    }
                    break;
                }
                case "move_pip":
                case "resize_task": {
                    int taskId = req.optInt("task_id", -1);
                    int x = req.optInt("x", 0);
                    int y = req.optInt("y", 0);
                    int w = req.optInt("w", 0);
                    int h = req.optInt("h", 0);
                    boolean isFinal = req.optBoolean("final", true);
                    if (taskId <= 0) {
                        resp.put("ok", false);
                        resp.put("error", "Missing task_id");
                    } else if (w < 120 || h < 120) {
                        resp.put("ok", false);
                        resp.put("error", "Invalid bounds size (min 120x120)");
                    } else {
                        int cw = clamp(w, 120, Math.max(120, width));
                        int ch = clamp(h, 120, Math.max(120, height));
                        int cx = clamp(x, 0, Math.max(0, width - cw));
                        int cy = clamp(y, 0, Math.max(0, height - ch));
                        Rect reqRect = new Rect(cx, cy, cx + cw, cy + ch);
                        MovePipResult mv = movePipTask(taskId, reqRect);
                        resp.put("ok", mv.error == null);
                        if (mv.error != null) {
                            resp.put("error", mv.error);
                        }
                        if (mv.actualBounds != null) {
                            JSONObject bObj = rectToJson(mv.actualBounds);
                            resp.put("bounds", bObj);
                            // For fire-and-forget WS drag frames (id==0), immediately notify browser if
                            // mode transitioned or Android adjusted/clamped bounds, or if move failed.
                            if (id == 0 && (mv.error != null || mv.transitioned || !rectCloseEnough(mv.actualBounds, reqRect))) {
                                JSONObject ev = new JSONObject();
                                ev.put("event", "pip_bounds");
                                ev.put("task_id", taskId);
                                ev.put("ok", mv.error == null);
                                ev.put("mode", mv.mode);
                                ev.put("bounds", bObj);
                                sendJsonPacket(ev);
                            }
                        }
                        if (mv.error == null && (isFinal || mv.transitioned)) {
                            pushTasksIfChanged(true);
                        }
                    }
                    break;
                }
                case "close": {
                    int taskId = req.optInt("task_id", -1);
                    if (taskId <= 0) {
                        resp.put("ok", false);
                        resp.put("error", "Missing task_id");
                    } else {
                        String err = removeTaskById(taskId);
                        resp.put("ok", err == null);
                        if (err != null) resp.put("error", err);
                        else pushTasksIfChanged(true);
                    }
                    break;
                }
                case "list_tasks": {
                    resp.put("ok", true);
                    resp.put("display_id", displayId);
                    resp.put("apps", queryDisplayTasks());
                    break;
                }
                case "list_installed": {
                    boolean force = req.optBoolean("force", false);
                    resp.put("ok", true);
                    resp.put("apps", queryInstalledApps(force));
                    break;
                }
                case "resize": {
                    int nw = req.optInt("width", width);
                    int nh = req.optInt("height", height);
                    int nd = req.optInt("dpi", dpi);
                    resizeDisplay(nw, nh, nd);
                    resp.put("ok", true);
                    resp.put("width", width);
                    resp.put("height", height);
                    resp.put("dpi", dpi);
                    break;
                }
                case "shutdown": {
                    resp.put("ok", true);
                    sendJsonPacket(resp);
                    running.set(false);
                    return;
                }
                default:
                    resp.put("ok", false);
                    resp.put("error", "Unknown cmd: " + cmd);
                    break;
            }
        } catch (Throwable t) {
            try {
                resp.put("ok", false);
                resp.put("error", t.getClass().getSimpleName() + ": " + t.getMessage());
            } catch (Throwable ignored) {}
        }
        sendJsonPacket(resp);
    }

    private String launchComponentOnDisplay(String comp) {
        if (displayId <= 0) return "Virtual display not ready";
        // Clear always-on-top / freeform if this package already has a floating task on our display
        int slash = comp.indexOf('/');
        if (slash > 0) {
            clearFloatingForPackage(comp.substring(0, slash));
        }
        // Wake our virtual display group before starting activity so Android never defers launch
        if (virtualDevice != null) {
            try {
                virtualDevice.getClass().getMethod("wakeUp").invoke(virtualDevice);
            } catch (Throwable ignored) {}
        }
        if (displayGroupId > 0 && powerManager != null) {
            try {
                Method wakeUp = PowerManager.class.getMethod(
                    "wakeUp", long.class, int.class, String.class, int.class);
                wakeUp.invoke(powerManager, SystemClock.uptimeMillis(), 2, "TeslaAppsLaunch", displayGroupId);
            } catch (Throwable ignored) {}
        }
        String err = runShellCmd(new String[]{
            "cmd", "activity", "start",
            "--display", String.valueOf(displayId),
            "-f", "0x10200000",
            "--windowingMode", "1",
            "-n", comp
        }, 3000);
        if (err == null && slash > 0) {
            ensureLaunchedTaskFullscreenAndDpi(comp.substring(0, slash));
        }
        return err;
    }

    /**
     * Because the VirtualDisplay's TaskDisplayArea has WINDOWING_MODE_FREEFORM enabled so
     * floating PiP windows can move pixel-accurately in SurfaceFlinger, re-launching an app
     * that had prior freeform bounds can occasionally re-open it in freeform mode (and at
     * base 100dpi). Verify the launched task is crisp fullscreen at userDpi immediately.
     */
    private void ensureLaunchedTaskFullscreenAndDpi(String pkg) {
        if (activityTaskManager == null || displayId <= 0 || pkg == null || pkg.isEmpty()) return;
        for (int attempt = 0; attempt < 4; attempt++) {
            if (attempt > 0) SystemClock.sleep(45);
            try {
                Method m = activityTaskManager.getClass().getMethod("getAllRootTaskInfosOnDisplay", int.class);
                List<?> rootTasks = (List<?>) m.invoke(activityTaskManager, displayId);
                if (rootTasks == null) continue;
                for (Object rt : rootTasks) {
                    if (!pkg.equals(taskPackageName(rt))) continue;
                    int tid = readIntField(rt, "taskId", -1);
                    if (tid <= 0) continue;
                    ensureTaskDensityDpi(rt, tid, true);
                    String mode = readWindowingModeName(rt);
                    Rect b = readTaskBounds(rt, tid);
                    boolean needsFs = !"fullscreen".equals(mode)
                        || (b != null && (b.width() < width - 4 || b.height() < height - 4));
                    if (needsFs) {
                        restoreTaskToFullscreen(tid, rt, true);
                    }
                    return;
                }
            } catch (Throwable ignored) {}
        }
    }

    private void applyUserDpiToAllDisplayTasks() {
        if (activityTaskManager == null || displayId <= 0) return;
        try {
            Method m = activityTaskManager.getClass().getMethod("getAllRootTaskInfosOnDisplay", int.class);
            List<?> rootTasks = (List<?>) m.invoke(activityTaskManager, displayId);
            if (rootTasks == null) return;
            for (Object rt : rootTasks) {
                int tid = readIntField(rt, "taskId", -1);
                if (tid <= 0 || isProtectedPkg(taskPackageName(rt))) continue;
                ensureTaskDensityDpi(rt, tid, true);
            }
        } catch (Throwable ignored) {}
    }

    private int readTaskDensityDpi(Object taskInfo) {
        if (taskInfo == null) return 0;
        try {
            Object cfg = readObjField(taskInfo, "configuration");
            if (cfg != null) {
                return readIntField(cfg, "densityDpi", 0);
            }
        } catch (Throwable ignored) {}
        return 0;
    }

    private boolean applyWctSetDensityDpi(Object token, int targetDpi) {
        if (windowOrganizerController == null || applyWctMethod == null || token == null || targetDpi <= 0) {
            return false;
        }
        try {
            Class<?> wctCls = Class.forName("android.window.WindowContainerTransaction");
            Class<?> tokCls = Class.forName("android.window.WindowContainerToken");
            Object wct = wctCls.getDeclaredConstructor().newInstance();
            wctCls.getMethod("setDensityDpi", tokCls, int.class).invoke(wct, token, targetDpi);
            applyWctMethod.invoke(windowOrganizerController, wct);
            return true;
        } catch (Throwable t) {
            Throwable cause = t.getCause() != null ? t.getCause() : t;
            log("WCT.setDensityDpi(" + targetDpi + ") skipped: "
                + cause.getClass().getSimpleName() + ": " + cause.getMessage());
            return false;
        }
    }

    private void ensureTaskDensityDpi(Object rt, int taskId, boolean force) {
        if (rt == null || taskId <= 0 || dpi <= displayBaseDpi()) return;
        int curDpi = readTaskDensityDpi(rt);
        if (curDpi == dpi) return;
        long now = SystemClock.uptimeMillis();
        synchronized (lastDpiApplyMs) {
            Long prev = lastDpiApplyMs.get(taskId);
            if (!force && prev != null && (now - prev) < 600L) {
                return;
            }
            lastDpiApplyMs.put(taskId, now);
        }
        Object token = readObjField(rt, "token");
        if (token != null) {
            applyWctSetDensityDpi(token, dpi);
        }
    }

    private void clearFloatingForPackage(String pkg) {
        if (activityTaskManager == null || displayId <= 0 || pkg == null || pkg.isEmpty()) return;
        try {
            Method m = activityTaskManager.getClass().getMethod("getAllRootTaskInfosOnDisplay", int.class);
            List<?> rootTasks = (List<?>) m.invoke(activityTaskManager, displayId);
            if (rootTasks == null) return;
            for (Object rt : rootTasks) {
                if (pkg.equals(taskPackageName(rt))) {
                    String mode = readWindowingModeName(rt);
                    if ("freeform".equals(mode) || "pinned".equals(mode)) {
                        int tid = readIntField(rt, "taskId", -1);
                        restoreTaskToFullscreen(tid, rt, true);
                    }
                }
            }
        } catch (Throwable ignored) {}
    }

    private String focusTaskOrComponent(int taskId, String comp) {
        if (displayId <= 0) return "Virtual display not ready";
        if (taskId > 0) {
            Object rt = findRootTaskOnDisplay(taskId);
            if (rt != null) {
                String mode = readWindowingModeName(rt);
                if ("pinned".equals(mode) || "freeform".equals(mode)) {
                    if (restoreTaskToFullscreen(taskId, rt, true)) {
                        if (activityTaskManager != null) {
                            try {
                                activityTaskManager.getClass()
                                    .getMethod("setFocusedTask", int.class)
                                    .invoke(activityTaskManager, taskId);
                            } catch (Throwable ignored) {}
                        }
                        log("Expanded floating task #" + taskId + " (" + taskPackageName(rt) + ") -> fullscreen " + width + "x" + height);
                        return null;
                    }
                }
            }
        }
        if (isValidComponent(comp)) {
            return launchComponentOnDisplay(comp);
        }
        if (taskId > 0 && activityTaskManager != null) {
            try {
                Method m = activityTaskManager.getClass().getMethod("setFocusedTask", int.class);
                m.invoke(activityTaskManager, taskId);
                return null;
            } catch (Throwable t) {
                log("setFocusedTask failed (" + t + ")");
            }
        }
        return "Missing valid component or task_id";
    }

    /**
     * Cleanly restore a pinned or freeform task back to true edge-to-edge fullscreen in BOTH
     * ActivityTaskManager and SurfaceFlinger.
     *
     * Android 16 quirk (verified live via dumpsys SurfaceFlinger):
     * Calling WCT setWindowingMode(FULLSCREEN) + setBounds(empty) alone updates logical Task.mBounds
     * to (0,0)-(W,H) while leaving SurfaceFlinger's Task layer toDisplayTransform=(tx,ty) and geomCrop
     * frozen at the old floating rect. Calling resizeTask(taskId, (0,0)-(W,H), 0) while in freeform
     * FIRST resets SurfaceFlinger's transform/crop to full display, then WCT clears alwaysOnTop and
     * restores WINDOWING_MODE_FULLSCREEN cleanly.
     */
    private boolean restoreTaskToFullscreen(int taskId, Object rt, boolean onTop) {
        if (rt == null || taskId <= 0) return false;
        Object token = readObjField(rt, "token");
        if (token == null) return false;
        String mode = readWindowingModeName(rt);
        if ("pinned".equals(mode)) {
            applyWctEnterFreeform(token, null);
        }
        if (resizeTaskMethod != null && activityTaskManager != null && width > 0 && height > 0) {
            try {
                resizeTaskMethod.invoke(activityTaskManager, taskId, new Rect(0, 0, width, height), 0);
            } catch (Throwable t) {
                Throwable cause = t.getCause() != null ? t.getCause() : t;
                log("restoreTaskToFullscreen resizeTask(" + taskId + ") skipped: "
                    + cause.getClass().getSimpleName() + ": " + cause.getMessage());
            }
        }
        return applyWctUnpin(token, onTop);
    }

    private Object findRootTaskOnDisplay(int taskId) {
        if (activityTaskManager == null || displayId <= 0 || taskId <= 0) return null;
        try {
            Method m = activityTaskManager.getClass().getMethod("getAllRootTaskInfosOnDisplay", int.class);
            List<?> rootTasks = (List<?>) m.invoke(activityTaskManager, displayId);
            if (rootTasks == null) return null;
            for (Object rt : rootTasks) {
                if (readIntField(rt, "taskId", -1) == taskId) {
                    return rt;
                }
            }
        } catch (Throwable t) {
            log("findRootTaskOnDisplay failed: " + t);
        }
        return null;
    }

    private static boolean isProtectedPkg(String pkg) {
        return pkg != null && (pkg.equals("com.koalamirror.launcher")
            || pkg.equals("com.koalamirror.auto")
            || pkg.startsWith("com.koalamirror.")
            || pkg.equals("com.google.android.projection.gearhead"));
    }

    private String taskPackageName(Object rt) {
        if (rt == null) return null;
        ComponentName topAct = (ComponentName) readObjField(rt, "topActivity");
        ComponentName baseAct = (ComponentName) readObjField(rt, "baseActivity");
        ComponentName chosen = topAct != null ? topAct : baseAct;
        return chosen != null ? chosen.getPackageName() : null;
    }

    private static JSONObject rectToJson(Rect r) throws Exception {
        JSONObject bObj = new JSONObject();
        bObj.put("x", r.left);
        bObj.put("y", r.top);
        bObj.put("w", r.width());
        bObj.put("h", r.height());
        return bObj;
    }

    private boolean applyWctEnterFreeform(Object token, Rect preBounds) {
        if (windowOrganizerController == null || applyWctMethod == null || token == null) return false;
        try {
            Class<?> wctCls = Class.forName("android.window.WindowContainerTransaction");
            Class<?> tokCls = Class.forName("android.window.WindowContainerToken");
            Object wct = wctCls.getDeclaredConstructor().newInstance();
            wctCls.getMethod("setWindowingMode", tokCls, int.class).invoke(wct, token, 5 /* WINDOWING_MODE_FREEFORM */);
            try {
                wctCls.getMethod("setAlwaysOnTop", tokCls, boolean.class).invoke(wct, token, Boolean.TRUE);
            } catch (Throwable ignored) {}
            if (dpi > displayBaseDpi()) {
                try {
                    wctCls.getMethod("setDensityDpi", tokCls, int.class).invoke(wct, token, dpi);
                } catch (Throwable ignored) {}
            }
            if (preBounds != null && preBounds.width() > 0 && preBounds.height() > 0) {
                wctCls.getMethod("setBounds", tokCls, Rect.class).invoke(wct, token, preBounds);
            }
            wctCls.getMethod("reorder", tokCls, boolean.class).invoke(wct, token, Boolean.TRUE);
            applyWctMethod.invoke(windowOrganizerController, wct);
            return true;
        } catch (Throwable t) {
            Throwable cause = t.getCause() != null ? t.getCause() : t;
            log("WindowContainerTransaction enterFreeform failed: "
                + cause.getClass().getSimpleName() + ": " + cause.getMessage());
            return false;
        }
    }

    private boolean applyWctUnpin(Object token, boolean onTop) {
        if (windowOrganizerController == null || applyWctMethod == null || token == null) return false;
        try {
            Class<?> wctCls = Class.forName("android.window.WindowContainerTransaction");
            Class<?> tokCls = Class.forName("android.window.WindowContainerToken");
            Object wct = wctCls.getDeclaredConstructor().newInstance();
            try {
                wctCls.getMethod("setAlwaysOnTop", tokCls, boolean.class).invoke(wct, token, Boolean.FALSE);
            } catch (Throwable ignored) {}
            wctCls.getMethod("setWindowingMode", tokCls, int.class).invoke(wct, token, 1 /* WINDOWING_MODE_FULLSCREEN */);
            wctCls.getMethod("setBounds", tokCls, Rect.class).invoke(wct, token, new Rect());
            if (dpi > displayBaseDpi()) {
                try {
                    wctCls.getMethod("setDensityDpi", tokCls, int.class).invoke(wct, token, dpi);
                } catch (Throwable ignored) {}
            }
            wctCls.getMethod("reorder", tokCls, boolean.class).invoke(wct, token, onTop);
            applyWctMethod.invoke(windowOrganizerController, wct);
            return true;
        } catch (Throwable t) {
            Throwable cause = t.getCause() != null ? t.getCause() : t;
            log("WindowContainerTransaction unpin(onTop=" + onTop + ") failed: "
                + cause.getClass().getSimpleName() + ": " + cause.getMessage());
            return false;
        }
    }

    /**
     * Build a slightly nudged (2px different) initial rect for WCT.setBounds() on freeform entry.
     * Passing explicit non-empty bounds inside WCT prevents LaunchParamsUtil.getDefaultFreeformSize()
     * from assigning the huge 570x400 default, while keeping preBounds != target ensures the
     * immediate IActivityTaskManager.resizeTask(taskId, target, 0) call is NEVER skipped by
     * Task.equivalentBounds() and always flushes SurfaceFlinger toDisplayTransform + geomCrop 1:1.
     */
    private Rect buildPreTransitionRect(Rect target) {
        int w = target.width();
        int h = target.height();
        int l = target.left;
        int t = target.top;
        int pw = (w + 2 <= width) ? (w + 2) : Math.max(120, w - 2);
        int ph = (h + 2 <= height) ? (h + 2) : Math.max(120, h - 2);
        int pl = clamp(l, 0, Math.max(0, width - pw));
        int pt = clamp(t, 0, Math.max(0, height - ph));
        Rect pre = new Rect(pl, pt, pl + pw, pt + ph);
        if (pre.equals(target)) {
            int altL = pl > 0 ? pl - 1 : Math.min(Math.max(0, width - pw), pl + 1);
            pre.set(altL, pt, altL + pw, pt + ph);
        }
        return pre;
    }

    private static final class MovePipResult {
        final String error;
        final Rect actualBounds;
        final String mode;
        final boolean transitioned;

        MovePipResult(String error, Rect actualBounds, String mode, boolean transitioned) {
            this.error = error;
            this.actualBounds = actualBounds;
            this.mode = mode;
            this.transitioned = transitioned;
        }
    }

    private MovePipResult movePipTask(int taskId, Rect requested) {
        if (displayId <= 0) return new MovePipResult("Virtual display not ready", null, "fullscreen", false);
        Object rt = findRootTaskOnDisplay(taskId);
        if (rt == null) return new MovePipResult("Task #" + taskId + " not found on virtual display", null, "fullscreen", false);
        String pkg = taskPackageName(rt);
        if (isProtectedPkg(pkg)) return new MovePipResult("Refusing to move protected package", null, "fullscreen", false);

        String mode = readWindowingModeName(rt);
        boolean transitioned = false;
        Rect target = new Rect(requested);

        // On Android 16, SystemUI's PipTaskOrganizer owns the SurfaceControl leash for WINDOWING_MODE_PINNED (2)
        // tasks and ignores external WCT.setBounds/resizeTask calls (leaving SurfaceFlinger toDisplayTransform frozen).
        // Transitioning once to WINDOWING_MODE_FREEFORM (5) + setAlwaysOnTop(true) hands surface positioning back to
        // WindowManager so IActivityTaskManager.resizeTask() moves the ACTUAL SurfaceFlinger layer pixels 1:1.
        if (!"freeform".equals(mode)) {
            String prevMode = mode;
            // If native PiP was oversized (e.g. 672x378 on 968x704 or 573x322 on 1194x738),
            // shrink cleanly to a compact ~34% width on transition while preserving aspect ratio
            // so the floating window can roam freely across the entire display.
            int maxCompactW = Math.max(246, Math.round(width * 0.34f));
            if ("pinned".equals(prevMode) && target.width() > maxCompactW) {
                int centerX = target.centerX();
                int centerY = target.centerY();
                int newW = maxCompactW;
                int newH = clamp(Math.round((float) newW * target.height() / Math.max(1, target.width())), 138, Math.max(138, height));
                int newL = clamp(centerX - newW / 2, 0, Math.max(0, width - newW));
                int newT = clamp(centerY - newH / 2, 0, Math.max(0, height - newH));
                target.set(newL, newT, newL + newW, newT + newH);
            }
            Object token = readObjField(rt, "token");
            Rect preRect = buildPreTransitionRect(target);
            if (token == null || !applyWctEnterFreeform(token, preRect)) {
                Rect cur = readTaskBounds(rt, taskId);
                return new MovePipResult("Unable to enter freeform mode for task #" + taskId, cur, mode, false);
            }
            transitioned = true;
            mode = "freeform";
            log("Transitioned task #" + taskId + " (" + pkg + ", " + prevMode + ") -> freeform always-on-top at " + target);
        }

        if (resizeTaskMethod == null || activityTaskManager == null) {
            Rect cur = readTaskBounds(rt, taskId);
            return new MovePipResult("IActivityTaskManager.resizeTask unavailable", cur, mode, transitioned);
        }

        try {
            if (transitioned) {
                // Give WM/Shell a tiny beat to finish collecting the freeform entry transition,
                // then apply exact target via resizeTask() (guaranteed != preRect so SurfaceFlinger
                // updates toDisplayTransform + geomCrop immediately, never reverting to 570x400).
                SystemClock.sleep(35);
            }
            resizeTaskMethod.invoke(activityTaskManager, taskId, target, 0 /* RESIZE_MODE_SYSTEM */);
            Rect actual = readAtmTaskBounds(taskId);
            if (transitioned && (actual == null || !rectCloseEnough(actual, target))) {
                for (int retry = 0; retry < 3; retry++) {
                    SystemClock.sleep(45);
                    resizeTaskMethod.invoke(activityTaskManager, taskId, target, 0);
                    actual = readAtmTaskBounds(taskId);
                    if (actual != null && rectCloseEnough(actual, target)) break;
                }
            }
            if (actual != null && actual.width() > 0 && actual.height() > 0) {
                // If Android enforced a larger minWidth/minHeight, keep the resulting box
                // clamped cleanly inside the virtual display so it never clips off-edge.
                if (actual.right > width || actual.bottom > height || actual.left < 0 || actual.top < 0) {
                    int aw = Math.min(actual.width(), width);
                    int ah = Math.min(actual.height(), height);
                    int fx = clamp(actual.left, 0, Math.max(0, width - aw));
                    int fy = clamp(actual.top, 0, Math.max(0, height - ah));
                    Rect clampedActual = new Rect(fx, fy, fx + aw, fy + ah);
                    if (!clampedActual.equals(actual)) {
                        resizeTaskMethod.invoke(activityTaskManager, taskId, clampedActual, 0);
                        Rect afterClamp = readAtmTaskBounds(taskId);
                        if (afterClamp != null && afterClamp.width() > 0 && afterClamp.height() > 0) {
                            actual = afterClamp;
                        } else {
                            actual = clampedActual;
                        }
                    }
                }
                return new MovePipResult(null, actual, mode, transitioned);
            }
            return new MovePipResult(null, target, mode, transitioned);
        } catch (Throwable t) {
            Throwable cause = t.getCause() != null ? t.getCause() : t;
            log("resizeTask(" + taskId + ") failed: " + cause.getClass().getSimpleName() + ": " + cause.getMessage());
            Rect cur = readTaskBounds(rt, taskId);
            return new MovePipResult("resizeTask failed: " + cause.getMessage(), cur, mode, transitioned);
        }
    }

    private static boolean rectCloseEnough(Rect a, Rect b) {
        return Math.abs(a.left - b.left) <= 6
            && Math.abs(a.top - b.top) <= 6
            && Math.abs(a.width() - b.width()) <= 10
            && Math.abs(a.height() - b.height()) <= 10;
    }

    private String minimizeFloatingTask(int taskId) {
        Object rt = findRootTaskOnDisplay(taskId);
        if (rt == null) return null; // Already gone; browser launcher handles non-floating minimize
        String mode = readWindowingModeName(rt);
        if (!"pinned".equals(mode) && !"freeform".equals(mode)) {
            return null;
        }
        String pkg = taskPackageName(rt);
        if (isProtectedPkg(pkg)) return "Refusing to minimize protected package";

        Object token = readObjField(rt, "token");
        if (token != null && restoreTaskToFullscreen(taskId, rt, false)) {
            Object after = findRootTaskOnDisplay(taskId);
            String afterMode = after != null ? readWindowingModeName(after) : "";
            if (after == null || (!"pinned".equals(afterMode) && !"freeform".equals(afterMode))) {
                log("Minimized floating task #" + taskId + " (" + pkg + ") -> moved to background dock");
                return null;
            }
            log("WCT unpin left task #" + taskId + " in mode=" + afterMode + " -> trying hidden/remove fallback");
            try {
                Class<?> wctCls = Class.forName("android.window.WindowContainerTransaction");
                Class<?> tokCls = Class.forName("android.window.WindowContainerToken");
                Object wct = wctCls.getDeclaredConstructor().newInstance();
                wctCls.getMethod("setHidden", tokCls, boolean.class).invoke(wct, token, Boolean.TRUE);
                applyWctMethod.invoke(windowOrganizerController, wct);
                return null;
            } catch (Throwable t) {
                log("WCT.setHidden fallback failed: " + t);
            }
        }
        log("Falling back to removeTask for floating task #" + taskId + " so it does not stay stuck");
        return removeTaskById(taskId);
    }

    private String removeTaskById(int taskId) {
        synchronized (lastDpiApplyMs) {
            lastDpiApplyMs.remove(taskId);
        }
        if (activityTaskManager != null) {
            try {
                Method m = activityTaskManager.getClass().getMethod("removeTask", int.class);
                Object res = m.invoke(activityTaskManager, taskId);
                if (res instanceof Boolean && (Boolean) res) {
                    return null;
                }
            } catch (Throwable t) {
                log("IActivityTaskManager.removeTask failed (" + t + "), falling back to cmd");
            }
        }
        return runShellCmd(new String[]{"cmd", "activity", "stack", "remove", String.valueOf(taskId)}, 2000);
    }

    private static String runShellCmd(String[] cmd, long timeoutMs) {
        Process p = null;
        try {
            ProcessBuilder pb = new ProcessBuilder(cmd);
            pb.redirectErrorStream(true);
            p = pb.start();
            StringBuilder out = new StringBuilder();
            try (BufferedReader br = new BufferedReader(new InputStreamReader(p.getInputStream(), StandardCharsets.UTF_8))) {
                String line;
                while ((line = br.readLine()) != null) {
                    if (out.length() < 512) {
                        if (out.length() > 0) out.append(' ');
                        out.append(line.trim());
                    }
                }
            }
            if (!p.waitFor(timeoutMs, TimeUnit.MILLISECONDS)) {
                p.destroyForcibly();
                return "Command timed out";
            }
            if (p.exitValue() != 0) {
                return out.length() > 0 ? out.toString() : ("exit " + p.exitValue());
            }
            return null;
        } catch (Throwable t) {
            return t.getMessage();
        } finally {
            if (p != null) {
                try { p.destroy(); } catch (Throwable ignored) {}
            }
        }
    }

    private JSONArray queryInstalledApps(boolean force) {
        long now = SystemClock.uptimeMillis();
        JSONArray cached = cachedInstalledApps;
        if (!force && cached != null && (now - cachedInstalledAtMs) < 60_000L) {
            return cached;
        }
        List<JSONObject> items = new ArrayList<>();
        Set<String> seen = new HashSet<>();
        try {
            PackageManager pm = sysCtx.getPackageManager();
            Intent intent = new Intent(Intent.ACTION_MAIN);
            intent.addCategory(Intent.CATEGORY_LAUNCHER);
            List<ResolveInfo> list = pm.queryIntentActivities(intent, 0);
            if (list != null) {
                for (ResolveInfo ri : list) {
                    ActivityInfo ai = ri.activityInfo;
                    if (ai == null || ai.packageName == null || ai.name == null) continue;
                    String pkg = ai.packageName;
                    String cls = ai.name;
                    String comp = pkg + "/" + cls;
                    if (!isValidComponent(comp) || !seen.add(comp)) continue;
                    String label = "";
                    try {
                        CharSequence cs = ri.loadLabel(pm);
                        if (cs != null) label = cs.toString().trim();
                    } catch (Throwable ignored) {}
                    if (label.isEmpty()) label = pkg;
                    JSONObject obj = new JSONObject();
                    obj.put("package", pkg);
                    obj.put("component", comp);
                    obj.put("label", label);
                    items.add(obj);
                }
            }
        } catch (Throwable t) {
            log("queryInstalledApps error: " + t);
        }

        Collections.sort(items, new Comparator<JSONObject>() {
            @Override
            public int compare(JSONObject a, JSONObject b) {
                String la = a.optString("label", "").toLowerCase(Locale.ROOT);
                String lb = b.optString("label", "").toLowerCase(Locale.ROOT);
                int c = la.compareTo(lb);
                if (c != 0) return c;
                return a.optString("package", "").compareTo(b.optString("package", ""));
            }
        });

        JSONArray arr = new JSONArray();
        for (JSONObject o : items) arr.put(o);
        cachedInstalledApps = arr;
        cachedInstalledAtMs = now;
        return arr;
    }

    private JSONArray queryDisplayTasks() {
        JSONArray arr = queryDisplayTasksViaAtm();
        if (arr != null) return arr;
        return queryDisplayTasksViaDumpsys();
    }

    private JSONArray queryDisplayTasksViaAtm() {
        if (activityTaskManager == null || displayId <= 0) return null;
        try {
            Method m = activityTaskManager.getClass().getMethod("getAllRootTaskInfosOnDisplay", int.class);
            List<?> rootTasks = (List<?>) m.invoke(activityTaskManager, displayId);
            if (rootTasks == null) return new JSONArray();

            int focusedTaskId = -1;
            try {
                Method fm = activityTaskManager.getClass().getMethod("getFocusedRootTaskInfo");
                Object focused = fm.invoke(activityTaskManager);
                if (focused != null) {
                    int fDisp = readIntField(focused, "displayId", -1);
                    if (fDisp == displayId) {
                        focusedTaskId = readIntField(focused, "taskId", -1);
                    }
                }
            } catch (Throwable ignored) {}

            PackageManager pm = sysCtx.getPackageManager();
            Map<String, String> labelCache = new HashMap<>();
            JSONArray out = new JSONArray();
            boolean assignedFocus = false;

            for (Object rt : rootTasks) {
                int tid = readIntField(rt, "taskId", -1);
                if (tid <= 0) continue;
                ComponentName topAct = (ComponentName) readObjField(rt, "topActivity");
                ComponentName baseAct = (ComponentName) readObjField(rt, "baseActivity");
                ComponentName chosen = topAct != null ? topAct : baseAct;
                if (chosen == null) continue;
                String pkg = chosen.getPackageName();
                if (pkg == null || pkg.isEmpty()) continue;
                String comp = chosen.flattenToShortString();
                if (!isValidComponent(comp)) {
                    comp = pkg + "/" + chosen.getClassName();
                    if (!isValidComponent(comp)) continue;
                }

                if (!isProtectedPkg(pkg)) {
                    ensureTaskDensityDpi(rt, tid, false);
                }

                boolean visible = readBoolField(rt, "visible", false);
                String mode = readWindowingModeName(rt);
                boolean isFloating = "pinned".equals(mode) || "freeform".equals(mode);
                boolean focused;
                if (focusedTaskId > 0) {
                    focused = (tid == focusedTaskId) && !isFloating;
                } else {
                    focused = !assignedFocus && visible && !isFloating;
                }
                if (focused) assignedFocus = true;

                String label = labelCache.get(pkg);
                if (label == null) {
                    label = resolveAppLabel(pm, pkg);
                    labelCache.put(pkg, label);
                }

                JSONObject item = new JSONObject();
                item.put("task_id", tid);
                item.put("package", pkg);
                item.put("component", comp);
                item.put("label", label);
                item.put("mode", mode);
                item.put("visible", visible);
                item.put("focused", focused);
                Rect bounds = readTaskBounds(rt, tid);
                if (bounds != null && bounds.width() > 0 && bounds.height() > 0) {
                    JSONObject bObj = new JSONObject();
                    bObj.put("x", bounds.left);
                    bObj.put("y", bounds.top);
                    bObj.put("w", bounds.width());
                    bObj.put("h", bounds.height());
                    item.put("bounds", bObj);
                }
                out.put(item);
            }
            return out;
        } catch (Throwable t) {
            log("ATM getAllRootTaskInfosOnDisplay failed (" + t + "), falling back to dumpsys");
            return null;
        }
    }

    private JSONArray queryDisplayTasksViaDumpsys() {
        JSONArray out = new JSONArray();
        if (displayId <= 0) return out;
        Process p = null;
        try {
            p = new ProcessBuilder("dumpsys", "activity", "activities").start();
            StringBuilder sb = new StringBuilder();
            try (BufferedReader br = new BufferedReader(new InputStreamReader(p.getInputStream(), StandardCharsets.UTF_8))) {
                String line;
                boolean inTarget = false;
                int targetIndent = -1;
                String marker = "Display #" + displayId;
                while ((line = br.readLine()) != null) {
                    String trimmed = line.trim();
                    int indent = line.length() - line.stripLeading().length();
                    if (trimmed.startsWith("Display #")) {
                        if (trimmed.startsWith(marker)
                            && (trimmed.length() == marker.length() || !Character.isDigit(trimmed.charAt(marker.length())))) {
                            inTarget = true;
                            targetIndent = indent;
                        } else if (inTarget) {
                            break;
                        }
                        continue;
                    }
                    if (inTarget) {
                        if (!trimmed.isEmpty() && indent <= targetIndent) break;
                        sb.append(line).append('\n');
                    }
                }
            }
            p.waitFor(1500, TimeUnit.MILLISECONDS);
            parseTargetDisplayDump(sb.toString(), out);
        } catch (Throwable t) {
            log("dumpsys task fallback error: " + t);
        } finally {
            if (p != null) {
                try { p.destroy(); } catch (Throwable ignored) {}
            }
        }
        return out;
    }

    private void parseTargetDisplayDump(String section, JSONArray out) throws Exception {
        PackageManager pm = sysCtx.getPackageManager();
        int curTid = -1;
        String curMode = "fullscreen";
        boolean curVis = false;
        String curComp = null;
        Rect curBounds = null;
        int focusedTid = -1;
        List<JSONObject> parsed = new ArrayList<>();

        for (String line : section.split("\n")) {
            String t = line.trim();
            if (t.startsWith("* Task{") || t.startsWith("Task{")) {
                if (curTid > 0 && curComp != null) {
                    addDumpsysTask(pm, parsed, curTid, curComp, curMode, curVis, curBounds);
                }
                curTid = -1;
                curMode = "fullscreen";
                curVis = false;
                curComp = null;
                curBounds = parseBoundsFromLine(t);
                int s = t.indexOf("Task{");
                int e = t.indexOf('}', s);
                String body = e > s ? t.substring(s + 5, e) : t.substring(s + 5);
                for (String tok : body.split("\\s+")) {
                    if (curTid < 0 && tok.startsWith("#") && tok.length() > 1) {
                        curTid = parseIntOr(tok.substring(1), -1);
                    } else if (tok.startsWith("I=")) {
                        String c = tok.substring(2);
                        if (isValidComponent(c)) curComp = c;
                    } else if (tok.startsWith("mode=")) {
                        curMode = tok.substring(5);
                    } else if ("visible=true".equals(tok)) {
                        curVis = true;
                    }
                }
            } else if (curTid > 0 && curBounds == null && (t.contains("CurrentConfiguration=") || t.contains("mBounds=Rect(") || t.contains("bounds=["))) {
                Rect b = parseBoundsFromLine(t);
                if (b != null && b.width() > 0 && b.height() > 0) {
                    curBounds = b;
                }
            } else if (t.contains("ActivityRecord{")) {
                String comp = extractActivityRecordComp(t);
                if (comp != null) {
                    if (t.startsWith("topResumedActivity=") || t.startsWith("Resumed:")) {
                        int rtid = extractActivityRecordTid(t);
                        if (rtid > 0 && focusedTid < 0) focusedTid = rtid;
                    } else if (curComp == null) {
                        curComp = comp;
                    }
                }
            }
        }
        if (curTid > 0 && curComp != null) {
            addDumpsysTask(pm, parsed, curTid, curComp, curMode, curVis, curBounds);
        }
        for (int i = 0; i < parsed.size(); i++) {
            JSONObject obj = parsed.get(i);
            boolean focused = focusedTid > 0
                ? (obj.optInt("task_id") == focusedTid)
                : (i == 0 && obj.optBoolean("visible"));
            obj.put("focused", focused);
            out.put(obj);
        }
    }

    private void addDumpsysTask(PackageManager pm, List<JSONObject> dst, int tid, String comp, String mode, boolean vis, Rect bounds) throws Exception {
        int slash = comp.indexOf('/');
        if (slash <= 0) return;
        String pkg = comp.substring(0, slash);
        JSONObject obj = new JSONObject();
        obj.put("task_id", tid);
        obj.put("package", pkg);
        obj.put("component", comp);
        obj.put("label", resolveAppLabel(pm, pkg));
        obj.put("mode", mode);
        obj.put("visible", vis);
        obj.put("focused", false);
        if (bounds != null && bounds.width() > 0 && bounds.height() > 0) {
            JSONObject bObj = new JSONObject();
            bObj.put("x", bounds.left);
            bObj.put("y", bounds.top);
            bObj.put("w", bounds.width());
            bObj.put("h", bounds.height());
            obj.put("bounds", bObj);
        }
        dst.add(obj);
    }

    private Rect readAtmTaskBounds(int taskId) {
        if (getTaskBoundsMethod == null || activityTaskManager == null || taskId <= 0) return null;
        try {
            Object res = getTaskBoundsMethod.invoke(activityTaskManager, taskId);
            if (res instanceof Rect) {
                Rect r = (Rect) res;
                if (r.width() > 0 && r.height() > 0) return r;
            }
        } catch (Throwable ignored) {}
        return null;
    }

    private Rect readTaskBounds(Object taskInfo, int taskId) {
        try {
            Object b = readObjField(taskInfo, "bounds");
            if (b instanceof Rect) {
                Rect r = (Rect) b;
                if (r.width() > 0 && r.height() > 0) return r;
            }
        } catch (Throwable ignored) {}
        try {
            Object cfg = readObjField(taskInfo, "configuration");
            if (cfg != null) {
                Object wc = readObjField(cfg, "windowConfiguration");
                if (wc != null) {
                    Object b = wc.getClass().getMethod("getBounds").invoke(wc);
                    if (b instanceof Rect) {
                        Rect r = (Rect) b;
                        if (r.width() > 0 && r.height() > 0) return r;
                    }
                }
            }
        } catch (Throwable ignored) {}
        return readAtmTaskBounds(taskId);
    }

    private static Rect parseBoundsFromLine(String line) {
        if (line == null) return null;
        // Format 1: bounds=[l,t][r,b]
        int bIdx = line.indexOf("bounds=[");
        if (bIdx >= 0) {
            int s1 = bIdx + 8;
            int e1 = line.indexOf("][", s1);
            int e2 = e1 > s1 ? line.indexOf(']', e1 + 2) : -1;
            if (e1 > s1 && e2 > e1 + 2) {
                String[] lt = line.substring(s1, e1).split(",");
                String[] rb = line.substring(e1 + 2, e2).split(",");
                if (lt.length == 2 && rb.length == 2) {
                    int l = parseIntOr(lt[0], -1);
                    int t = parseIntOr(lt[1], -1);
                    int r = parseIntOr(rb[0], -1);
                    int b = parseIntOr(rb[1], -1);
                    if (r > l && b > t) return new Rect(l, t, r, b);
                }
            }
        }
        // Format 2: mBounds=Rect(l, t - r, b)
        int mIdx = line.indexOf("mBounds=Rect(");
        if (mIdx >= 0) {
            int s = mIdx + 13;
            int e = line.indexOf(')', s);
            if (e > s) {
                String inner = line.substring(s, e);
                String[] halves = inner.split(" - ");
                if (halves.length == 2) {
                    String[] lt = halves[0].split(",");
                    String[] rb = halves[1].split(",");
                    if (lt.length == 2 && rb.length == 2) {
                        int l = parseIntOr(lt[0], -1);
                        int t = parseIntOr(lt[1], -1);
                        int r = parseIntOr(rb[0], -1);
                        int b = parseIntOr(rb[1], -1);
                        if (r > l && b > t) return new Rect(l, t, r, b);
                    }
                }
            }
        }
        return null;
    }

    private static String extractActivityRecordComp(String line) {
        int s = line.indexOf("ActivityRecord{");
        if (s < 0) return null;
        int e = line.indexOf('}', s);
        String body = e > s ? line.substring(s + 15, e) : line.substring(s + 15);
        for (String tok : body.split("\\s+")) {
            if (isValidComponent(tok)) return tok;
        }
        return null;
    }

    private static int extractActivityRecordTid(String line) {
        int s = line.indexOf("ActivityRecord{");
        if (s < 0) return -1;
        int e = line.indexOf('}', s);
        String body = e > s ? line.substring(s + 15, e) : line.substring(s + 15);
        for (String tok : body.split("\\s+")) {
            if (tok.startsWith("t") && tok.length() > 1) {
                int v = parseIntOr(tok.substring(1), -1);
                if (v > 0) return v;
            }
        }
        return -1;
    }

    private static String resolveAppLabel(PackageManager pm, String pkg) {
        try {
            CharSequence cs = pm.getApplicationLabel(pm.getApplicationInfo(pkg, 0));
            if (cs != null && cs.length() > 0) return cs.toString().trim();
        } catch (Throwable ignored) {}
        return pkg;
    }

    private static String readWindowingModeName(Object taskInfo) {
        try {
            Object cfg = readObjField(taskInfo, "configuration");
            if (cfg != null) {
                Object wc = readObjField(cfg, "windowConfiguration");
                if (wc != null) {
                    int m = (Integer) wc.getClass().getMethod("getWindowingMode").invoke(wc);
                    switch (m) {
                        case 1: return "fullscreen";
                        case 2: return "pinned";
                        case 5: return "freeform";
                        case 6: return "multi-window";
                        default: return "fullscreen";
                    }
                }
            }
        } catch (Throwable ignored) {}
        return "fullscreen";
    }

    private static Object readObjField(Object obj, String name) {
        Class<?> c = obj.getClass();
        while (c != null) {
            try {
                Field f = c.getDeclaredField(name);
                f.setAccessible(true);
                return f.get(obj);
            } catch (NoSuchFieldException ignored) {
                c = c.getSuperclass();
            } catch (Throwable t) {
                return null;
            }
        }
        return null;
    }

    private static int readIntField(Object obj, String name, int defVal) {
        Object v = readObjField(obj, name);
        return v instanceof Integer ? (Integer) v : defVal;
    }

    private static boolean readBoolField(Object obj, String name, boolean defVal) {
        Object v = readObjField(obj, name);
        return v instanceof Boolean ? (Boolean) v : defVal;
    }

    private static boolean isValidComponent(String comp) {
        if (comp == null || comp.isEmpty() || comp.length() > 256) return false;
        int slash = comp.indexOf('/');
        if (slash <= 0 || slash == comp.length() - 1 || comp.indexOf('/', slash + 1) >= 0) {
            return false;
        }
        String pkg = comp.substring(0, slash);
        String cls = comp.substring(slash + 1);
        if (!pkg.contains(".") || pkg.startsWith(".") || pkg.endsWith(".") || pkg.contains("..") || pkg.contains("$")) {
            return false;
        }
        if (cls.endsWith(".") || cls.contains("..")) return false;
        for (int i = 0; i < comp.length(); i++) {
            char ch = comp.charAt(i);
            boolean ok = (ch >= 'a' && ch <= 'z') || (ch >= 'A' && ch <= 'Z')
                || (ch >= '0' && ch <= '9') || ch == '.' || ch == '_' || ch == '$' || ch == '/';
            if (!ok) return false;
        }
        return true;
    }

    private void cleanup() {
        if (!cleanupDone.compareAndSet(false, true)) return;
        running.set(false);
        closeActiveClient();
        if (serverSocket != null) {
            try { serverSocket.close(); } catch (Throwable ignored) {}
            serverSocket = null;
        }
        if (backdropLayer != null) {
            try {
                SurfaceControl.Transaction tx = new SurfaceControl.Transaction();
                try {
                    tryInvoke(tx, "remove", new Class[]{SurfaceControl.class}, new Object[]{backdropLayer});
                    tx.apply();
                } finally {
                    tx.close();
                }
                backdropLayer.release();
            } catch (Throwable ignored) {}
            backdropLayer = null;
        }
        if (displayWakeLock != null) {
            try {
                if (displayWakeLock.isHeld()) displayWakeLock.release();
            } catch (Throwable ignored) {}
            displayWakeLock = null;
        }
        if (virtualDisplay != null) {
            try { virtualDisplay.release(); } catch (Throwable ignored) {}
            virtualDisplay = null;
            SystemClock.sleep(80);
        }
        if (iDisplayManager != null && virtualDisplayCallback != null) {
            try {
                Class<?> cbCls = Class.forName("android.hardware.display.IVirtualDisplayCallback");
                iDisplayManager.getClass()
                    .getMethod("releaseVirtualDisplay", cbCls)
                    .invoke(iDisplayManager, virtualDisplayCallback);
            } catch (Throwable ignored) {}
        }
        if (virtualDevice != null) {
            closeVirtualDeviceQuietly();
            SystemClock.sleep(100);
        }
        synchronized (codecLock) {
            stopEncoderLocked();
        }
        if (persistentSurface != null) {
            try { persistentSurface.release(); } catch (Throwable ignored) {}
            persistentSurface = null;
        }
        log("Cleaned up display #" + displayId + ", encoder, surface, and socket");
    }
}
