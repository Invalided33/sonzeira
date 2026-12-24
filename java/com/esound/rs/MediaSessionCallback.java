package com.esound.rs;

import android.media.session.MediaSession;

/**
 * Receives transport commands the system dispatches to a MediaSession.
 *
 * On Android 13+ (API 33) the media card in the shade and on the
 * lock screen renders its transport buttons from
 * {@code PlaybackState.getActions()} rather than from
 * {@code Notification.addAction()}. When the user taps one of those
 * buttons the framework calls back on
 * {@code MediaSession.Callback.onPlay / onPause / onSkipToNext /
 * onSkipToPrevious / onSeekTo}, bypassing the
 * {@code setMediaButtonReceiver(PendingIntent)} broadcast entirely.
 * This class is the smallest possible bridge that forwards those
 * callbacks to native Rust via a single static method.
 *
 * {@code MediaSession.Callback} is an abstract class (not an
 * interface), so {@code java.lang.reflect.Proxy} and the
 * {@code DynamicProxy} glue that jni-min-helper ships can't
 * subclass it — a real Java source file compiled into the APK's
 * DEX is the only workable path.
 *
 * All the real work (queue handling, Oboe pause/resume, seek
 * through the symphonia demuxer) lives in Rust; this file never
 * stores per-track state.
 */
public class MediaSessionCallback extends MediaSession.Callback {
    static {
        // NativeActivity loads `libesound_rs.so` on the UI thread
        // via the manifest `android.app.lib_name` metadata. The
        // symbol is in the process's global symbol table from then
        // on, but the JVM still needs an explicit `loadLibrary` on
        // the class that owns the native method before it will look
        // for `Java_com_esound_rs_MediaSessionCallback_onTransport`
        // — without this, calling onTransport from outside the main
        // thread (which is exactly what MediaSession does to
        // deliver Play / Pause / etc.) throws
        // `UnsatisfiedLinkError: No implementation found`.
        System.loadLibrary("esound_rs");
    }

    /// Transport action codes. Must match the matching Rust enum
    /// in {@code src/media_session/android_impl.rs}.
    public static final int ACTION_PLAY = 0;
    public static final int ACTION_PAUSE = 1;
    public static final int ACTION_NEXT = 2;
    public static final int ACTION_PREV = 3;
    public static final int ACTION_SEEK_TO = 4;

    /// Implemented in Rust by the
    /// {@code Java_com_esound_rs_MediaSessionCallback_onTransport}
    /// JNI export in {@code media_session::android_impl}. {@code arg}
    /// is the seek position in milliseconds for {@code ACTION_SEEK_TO}
    /// and zero otherwise.
    public static native void onTransport(int action, long arg);

    @Override
    public void onPlay() {
        onTransport(ACTION_PLAY, 0);
    }

    @Override
    public void onPause() {
        onTransport(ACTION_PAUSE, 0);
    }

    @Override
    public void onSkipToNext() {
        onTransport(ACTION_NEXT, 0);
    }

    @Override
    public void onSkipToPrevious() {
        onTransport(ACTION_PREV, 0);
    }

    @Override
    public void onSeekTo(long pos) {
        onTransport(ACTION_SEEK_TO, pos);
    }

    @Override
    public void onStop() {
        onTransport(ACTION_PAUSE, 0);
    }
}
