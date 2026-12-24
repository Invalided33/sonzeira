package com.esound.rs;

import android.app.NativeActivity;
import android.app.PendingIntent;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.content.pm.PackageInstaller;
import android.media.AudioAttributes;
import android.media.AudioFocusRequest;
import android.media.AudioManager;
import android.os.Build;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.util.Log;
import android.view.View;
import android.view.WindowInsets;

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

    // Rust waits for one answer to each installUpdate call.
    private static native void onInstallResult(int status);

    /**
     * Give a new version of the app to the package installer. Android asks the
     * user first, unless it is version 12 or later and trusts the app already.
     */
    public void installUpdate(String path) throws IOException {
        File apk = new File(path);
        PackageInstaller installer = getPackageManager().getPackageInstaller();
        PackageInstaller.SessionParams params = new PackageInstaller.SessionParams(
                PackageInstaller.SessionParams.MODE_FULL_INSTALL);
        params.setAppPackageName(getPackageName());
        params.setSize(apk.length());
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            params.setRequireUserAction(
                    PackageInstaller.SessionParams.USER_ACTION_NOT_REQUIRED);
        }
        int id = installer.createSession(params);
        try (PackageInstaller.Session session = installer.openSession(id)) {
            try (InputStream in = new FileInputStream(apk);
                    OutputStream out = session.openWrite("app", 0, apk.length())) {
                byte[] buffer = new byte[1 << 16];
                for (int read; (read = in.read(buffer)) > 0; ) {
                    out.write(buffer, 0, read);
                }
                session.fsync(out);
            }
            // Before Android 13 any app can send to a registered receiver, and
            // this one starts the activity it is told to. Nobody else knows the
            // name of the action.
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
        super.onCreate(savedInstanceState);
        watchKeyboard();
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
