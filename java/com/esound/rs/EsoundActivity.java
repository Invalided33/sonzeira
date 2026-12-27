package com.esound.rs;

import android.Manifest;
import android.app.AppOpsManager;
import android.app.NativeActivity;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.content.ActivityNotFoundException;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.content.pm.PackageInstaller;
import android.media.AudioAttributes;
import android.media.AudioFocusRequest;
import android.media.AudioManager;
import android.net.ConnectivityManager;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.provider.Settings;
import android.util.Log;
import android.view.KeyEvent;
import android.view.View;
import android.view.WindowInsets;
import android.widget.Toast;

import java.io.File;
import java.io.FileInputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.util.UUID;

/**
 * Native activity hosting Android audio focus and process teardown.
 *
 * Why this exists: on Samsung One UI 8 (Android 16), swiping the app
 * off Recents triggers the usual Activity destruction path but does
 * NOT call {@code onTaskRemoved} on the attached foreground service.
 * Meanwhile {@code winit 0.30.13}'s android backend ignores the
 * {@code MainEvent::Destroy} notification (only a TODO warn), so the
 * Rust main loop keeps running after the Activity is destroyed.
 *
 * The resulting state — a live Rust process, an Activity whose
 * window has been torn down, and an FGS that never got its
 * {@code onTaskRemoved} callback — is exactly what the Android
 * watchdog flags as an ANR, and then OneUI force-closes the app
 * about 10s later. The ANR also convinces the ActivityManager that
 * our FGS "crashed", so it schedules a restart ~75s later — which
 * manifests to the user as the app re-appearing on its own, stuck
 * on a splash, or still playing audio from the restarted service
 * shell.
 *
 * Intercepting onDestroy here lets us stop the FGS cleanly and
 * {@code halt(0)} the process BEFORE Android starts the ANR timer.
 * The app is gone, the audio stops, and no restart is scheduled
 * because the service was stopped explicitly.
 *
 * {@code Runtime.halt(0)} is used instead of {@code System.exit} so
 * JVM shutdown hooks (and any vendor-side "please survive" hooks)
 * are bypassed — the call goes straight through libc's {@code _exit}.
 */
public class EsoundActivity extends NativeActivity {
    private static final String TAG = "esound_rs.act";
    private AudioFocusRequest playbackFocus;

    // Rust serializes requests with transport commands. Each listener captures
    // its own id so a queued event cannot resume a later playback session.
    private static native void onAudioFocusChanged(long id, int change);

    public int requestPlaybackFocus(final long id) {
        abandonPlaybackFocus();
        AudioManager manager = getSystemService(AudioManager.class);
        AudioAttributes attrs = new AudioAttributes.Builder()
                .setUsage(AudioAttributes.USAGE_MEDIA)
                .setContentType(AudioAttributes.CONTENT_TYPE_MUSIC)
                .build();
        playbackFocus = new AudioFocusRequest.Builder(AudioManager.AUDIOFOCUS_GAIN)
                .setAudioAttributes(attrs)
                .setAcceptsDelayedFocusGain(true)
                // Let Android lower music briefly for lock sounds and
                // notifications. A call still takes transient focus.
                .setWillPauseWhenDucked(false)
                .setOnAudioFocusChangeListener(new AudioManager.OnAudioFocusChangeListener() {
                    @Override
                    public void onAudioFocusChange(int change) {
                        Log.i(TAG, "focus id=" + id + " change=" + change);
                        onAudioFocusChanged(id, change);
                    }
                }, new Handler(Looper.getMainLooper()))
                .build();
        int result = manager.requestAudioFocus(playbackFocus);
        Log.i(TAG, "request focus id=" + id + " result=" + result);
        if (result == AudioManager.AUDIOFOCUS_REQUEST_FAILED) {
            abandonPlaybackFocus();
        }
        return result;
    }

    public void abandonPlaybackFocus() {
        if (playbackFocus != null) {
            getSystemService(AudioManager.class).abandonAudioFocusRequest(playbackFocus);
            playbackFocus = null;
        }
    }

    /** A key of a headset goes to whoever plays, also if that is another app. */
    public void pressMediaKey(int code) {
        AudioManager manager = getSystemService(AudioManager.class);
        manager.dispatchMediaKeyEvent(new KeyEvent(KeyEvent.ACTION_DOWN, code));
        manager.dispatchMediaKeyEvent(new KeyEvent(KeyEvent.ACTION_UP, code));
    }

    // Rust waits for one answer to each installUpdate call.
    private static native void onInstallResult(int status);

    private static final String UPDATING = "updating";
    /** The new version, while the user is in the settings to allow it. */
    private String waiting;
    private Toast hint;
    /** Android ended the app meanwhile, and the user did allow it. */
    private boolean goesOn;
    private final AppOpsManager.OnOpChangedListener allowed =
            new AppOpsManager.OnOpChangedListener() {
                @Override
                public void onOpChanged(String op, String packageName) {
                    if (getPackageManager().canRequestPackageInstalls()) {
                        startActivity(comeBack());
                    }
                }
            };

    /**
     * Replace the app with the new version in this file. The first time, the
     * user has to allow that in the settings. If the package installer had to
     * send them there, it would leave them there, with the settings in the
     * place of the app.
     */
    public void installUpdate(final String path) {
        if (getPackageManager().canRequestPackageInstalls()) {
            install(path);
            return;
        }
        runOnUiThread(new Runnable() {
            @Override
            public void run() {
                try {
                    startActivity(new Intent(Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES,
                            Uri.fromParts("package", getPackageName(), null)));
                } catch (ActivityNotFoundException e) {
                    Log.w(TAG, "install", e);
                    onInstallResult(PackageInstaller.STATUS_FAILURE);
                    return;
                }
                waiting = path;
                String op = AppOpsManager.permissionToOp(
                        Manifest.permission.REQUEST_INSTALL_PACKAGES);
                if (op != null) {
                    getSystemService(AppOpsManager.class)
                            .startWatchingMode(op, getPackageName(), allowed);
                }
                // Android 8 tells nobody that the user allows this, and Android 11
                // ends the app as soon as they do. Then nobody else can bring it
                // back.
                int text = op == null || Build.VERSION.SDK_INT == Build.VERSION_CODES.R
                        ? R.string.update_allow_and_return : R.string.update_allow;
                hint = Toast.makeText(EsoundActivity.this,
                        UpdateReceiver.speaking(EsoundActivity.this).getText(text),
                        Toast.LENGTH_LONG);
                hint.show();
            }
        });
    }

    @Override
    protected void onResume() {
        super.onResume();
        final String path = waiting;
        if (path == null) {
            return;
        }
        waiting = null;
        hint.cancel();
        getSystemService(AppOpsManager.class).stopWatchingMode(allowed);
        if (!getPackageManager().canRequestPackageInstalls()) {
            onInstallResult(PackageInstaller.STATUS_FAILURE_ABORTED);
            return;
        }
        new Thread(new Runnable() {
            @Override
            public void run() {
                install(path);
            }
        }).start();
    }

    /** Whether to go on with an update that Android interrupted. */
    public boolean goesOnUpdating() {
        return goesOn;
    }

    @Override
    protected void onSaveInstanceState(Bundle state) {
        super.onSaveInstanceState(state);
        state.putBoolean(UPDATING, waiting != null);
    }

    /** Whether the user pays for what goes over the network. */
    public boolean isNetworkMetered() {
        return getSystemService(ConnectivityManager.class).isActiveNetworkMetered();
    }

    /** Whether the app opens again after an update, see {@link UpdateReceiver}. */
    public boolean returnsByItself() {
        return Build.VERSION.SDK_INT < Build.VERSION_CODES.Q || Build.VERSION.SDK_INT >= 37;
    }

    /** Whether there can be a notification to open it. */
    public boolean canNotify() {
        return getSystemService(NotificationManager.class).areNotificationsEnabled();
    }

    /**
     * Hand the file to the package installer, whose answer comes later. Before
     * Android 12 it always asks the user first. After that it only asks if the
     * last update was seconds ago, or if the app targets too old an Android.
     */
    private void install(String path) {
        PackageInstaller installer = getPackageManager().getPackageInstaller();
        int id = 0;
        try {
            File apk = new File(path);
            PackageInstaller.SessionParams params = new PackageInstaller.SessionParams(
                    PackageInstaller.SessionParams.MODE_FULL_INSTALL);
            params.setAppPackageName(getPackageName());
            params.setSize(apk.length());
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                params.setRequireUserAction(
                        PackageInstaller.SessionParams.USER_ACTION_NOT_REQUIRED);
            }
            id = installer.createSession(params);
            try (PackageInstaller.Session session = installer.openSession(id)) {
                copy(apk, session);
                // Before Android 13 any app can send to a registered receiver,
                // and this one starts the activity it is told to. Nobody else
                // knows the name of the action.
                String action = getPackageName() + ".INSTALL." + UUID.randomUUID();
                listenForResult(action);
                int flags = PendingIntent.FLAG_UPDATE_CURRENT;
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                    flags |= PendingIntent.FLAG_MUTABLE; // The installer adds the result.
                }
                Intent result = new Intent(action).setPackage(getPackageName());
                session.commit(PendingIntent.getBroadcast(this, id, result, flags)
                        .getIntentSender());
            }
        } catch (IOException | RuntimeException e) {
            Log.w(TAG, "install", e);
            if (id != 0) {
                installer.abandonSession(id); // Its copy of the file would stay.
            }
            // The installer first takes the space for the whole file.
            onInstallResult(e instanceof IOException
                    ? PackageInstaller.STATUS_FAILURE_STORAGE
                    : PackageInstaller.STATUS_FAILURE);
        }
    }

    private static void copy(File apk, PackageInstaller.Session session) throws IOException {
        try (InputStream in = new FileInputStream(apk);
                OutputStream out = session.openWrite("app", 0, apk.length())) {
            byte[] buffer = new byte[1 << 16];
            for (int read; (read = in.read(buffer)) > 0; ) {
                out.write(buffer, 0, read);
            }
            session.fsync(out);
        }
    }

    private void listenForResult(String action) {
        BroadcastReceiver receiver = new BroadcastReceiver() {
            @Override
            public void onReceive(Context context, Intent intent) {
                int status = intent.getIntExtra(PackageInstaller.EXTRA_STATUS,
                        PackageInstaller.STATUS_FAILURE);
                Log.i(TAG, "install status=" + status + " "
                        + intent.getStringExtra(PackageInstaller.EXTRA_STATUS_MESSAGE));
                if (status == PackageInstaller.STATUS_PENDING_USER_ACTION) {
                    Intent question = intent.getParcelableExtra(Intent.EXTRA_INTENT);
                    startActivity(question);
                    return;
                }
                unregisterReceiver(this);
                onInstallResult(status);
            }
        };
        IntentFilter filter = new IntentFilter(action);
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            registerReceiver(receiver, filter, Context.RECEIVER_NOT_EXPORTED);
        } else {
            registerReceiver(receiver, filter);
        }
    }

    private static final String SHOW_PLAYER = "com.esound.rs.action.SHOW_PLAYER";

    private static native void onShowPlayer();

    /**
     * Rust does not survive a second activity, so the one that is there comes
     * to the front.
     */
    private Intent comeBack() {
        return new Intent(this, EsoundActivity.class)
                .setFlags(Intent.FLAG_ACTIVITY_NEW_TASK
                        | Intent.FLAG_ACTIVITY_CLEAR_TOP
                        | Intent.FLAG_ACTIVITY_SINGLE_TOP);
    }

    /** What a tap on the notification does. */
    public PendingIntent showPlayer() {
        return PendingIntent.getActivity(this, 0, comeBack().setAction(SHOW_PLAYER),
                PendingIntent.FLAG_IMMUTABLE);
    }

    @Override
    protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        if (SHOW_PLAYER.equals(intent.getAction())) {
            onShowPlayer();
        }
    }

    private static native void onKeyboardChanged(boolean open);

    /**
     * The keyboard keeps the press of the back button that closes it. Its place
     * at the bottom of the window is all that tells the app.
     */
    private void watchKeyboard() {
        getWindow().getDecorView().setOnApplyWindowInsetsListener(
                new View.OnApplyWindowInsetsListener() {
                    private boolean open;

                    @Override
                    public WindowInsets onApplyWindowInsets(View view, WindowInsets insets) {
                        if (open != hasKeyboard(insets)) {
                            open = !open;
                            onKeyboardChanged(open);
                        }
                        return view.onApplyWindowInsets(insets);
                    }
                });
    }

    private static boolean hasKeyboard(WindowInsets insets) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            return insets.isVisible(WindowInsets.Type.ime());
        }
        // Only one of these counts the keyboard, and both count the buttons.
        return insets.getSystemWindowInsetBottom() > insets.getStableInsetBottom();
    }

    static {
        // Load the Rust shared library in the Activity's class loader
        // so JNI exports from `libesound_rs.so` resolve correctly when
        // the Java-side helpers in this package reference them.
        System.loadLibrary("esound_rs");
    }

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        Log.i(TAG, "onCreate");
        // Rust starts in there and may ask for it.
        goesOn = savedInstanceState != null && savedInstanceState.getBoolean(UPDATING)
                && getPackageManager().canRequestPackageInstalls();
        super.onCreate(savedInstanceState);
        watchKeyboard();
        UpdateReceiver.clear(this);
    }

    @Override
    protected void onDestroy() {
        Log.i(TAG, "onDestroy ENTER isFinishing=" + isFinishing()
                + " isChangingConfigurations=" + isChangingConfigurations());

        // Tear down the FGS first so ActivityManager sees the service as
        // "stop-requested" rather than "crashed". Without this the system
        // would try to restart the service after we halt, spawning a
        // zombie process with no Activity/Rust to receive input.
        try {
            Intent i = new Intent(this, PlaybackService.class);
            boolean stopped = stopService(i);
            Log.i(TAG, "onDestroy: stopService returned " + stopped);
        } catch (Throwable t) {
            Log.w(TAG, "onDestroy: stopService failed", t);
        }

        // Deliberately SKIP super.onDestroy(). The default
        // NativeActivity.onDestroy posts MainEvent::Destroy to the
        // native event loop and then BLOCKS on an internal condvar
        // waiting for the Rust side to acknowledge it. winit 0.30.13
        // ignores MainEvent::Destroy entirely (it just logs a TODO
        // warn and continues the main loop), so super.onDestroy()
        // never returns — we observed the whole process sitting
        // there for a full minute after the swipe, audio still
        // playing, before Samsung's own watchdog eventually gave up.
        //
        // halt(0) tears the whole process down (every thread, the
        // Oboe stream, the audio callback, the Rust runtime, the JVM)
        // through libc's _exit, which is what we want anyway. There
        // is nothing useful super.onDestroy() does that survives a
        // process-wide exit.
        Log.i(TAG, "onDestroy → Runtime.halt(0)");
        Runtime.getRuntime().halt(0);
    }
}
