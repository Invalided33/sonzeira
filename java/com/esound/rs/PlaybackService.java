package com.esound.rs;

import android.app.ActivityManager;
import android.app.Notification;
import android.app.Service;
import android.content.ComponentCallbacks2;
import android.content.Context;
import android.content.Intent;
import android.content.res.Configuration;
import android.os.Build;
import android.os.IBinder;
import android.os.Process;
import android.util.Log;

import java.util.List;

/**
 * Minimal foreground-service shell for background audio playback.
 *
 * Currently instrumented for A35 / One UI 7 diagnostics: every
 * `Service` lifecycle callback logs with the `esound_rs.svc` tag so
 * `adb logcat -s esound_rs.svc:V` tells us exactly which Samsung
 * actually honours (or skips) when the user swipes the app off
 * Recents. Keep an eye on:
 *
 *  - `onTaskRemoved` — called on swipe-off recents (expected).
 *  - `onTrimMemory TRIM_COMPLETE/UI_HIDDEN` — Samsung's substitute
 *    when the process is kept alive after swipe.
 *  - `onDestroy` — the Service dying for any reason.
 *
 * On `onTaskRemoved` we hard-halt the process with
 * `Runtime.getRuntime().halt(0)` so the audio stream, Rust runtime,
 * and shade notification all go away regardless of what vendor
 * hardening does. `halt` bypasses JVM shutdown hooks and goes
 * straight through the libc `_exit` path, so a vendor-side
 * "survive-the-kill" hook can't intercept it.
 */
public class PlaybackService extends Service {
    private static final String TAG = "esound_rs.svc";
    private static final int NOTIFICATION_ID = 1337;

    @Override
    public void onCreate() {
        super.onCreate();
        Log.i(TAG, "onCreate pid=" + Process.myPid() + " tid=" + Process.myTid());
    }

    @Override
    public IBinder onBind(Intent intent) {
        Log.i(TAG, "onBind (should never happen, we are start-only)");
        return null;
    }

    @Override
    public boolean onUnbind(Intent intent) {
        Log.i(TAG, "onUnbind");
        return super.onUnbind(intent);
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        Log.i(TAG, "onStartCommand startId=" + startId + " flags=" + flags
                + " intent=" + (intent == null ? "null" : intent.toString()));
        if (intent == null) {
            Log.w(TAG, "null intent — nothing to do");
            return START_NOT_STICKY;
        }
        Notification notif = intent.getParcelableExtra("notification");
        if (notif == null) {
            Log.w(TAG, "no notification extra; stopping self");
            stopSelf();
            return START_NOT_STICKY;
        }
        try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                // FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK = 2 — required on
                // API 29+ when the service plays audio and we declared
                // `foregroundServiceType="mediaPlayback"` in the manifest.
                startForeground(NOTIFICATION_ID, notif, 2);
            } else {
                startForeground(NOTIFICATION_ID, notif);
            }
            Log.i(TAG, "startForeground OK (id=" + NOTIFICATION_ID + ")");
        } catch (Throwable t) {
            Log.e(TAG, "startForeground failed", t);
            stopSelf();
            return START_NOT_STICKY;
        }
        return START_NOT_STICKY;
    }

    @Override
    public void onTaskRemoved(Intent rootIntent) {
        Log.i(TAG, "onTaskRemoved ENTER rootIntent=" + rootIntent
                + " pid=" + Process.myPid());
        try {
            ActivityManager am = (ActivityManager) getSystemService(Context.ACTIVITY_SERVICE);
            if (am != null) {
                List<ActivityManager.AppTask> tasks = am.getAppTasks();
                Log.i(TAG, "onTaskRemoved: getAppTasks().size=" + tasks.size());
            }
        } catch (Throwable t) {
            Log.w(TAG, "onTaskRemoved: getAppTasks failed", t);
        }

        // CRITICAL: mark the service as cleanly stopped BEFORE halting the
        // process. Without this the ActivityManager sees a FGS process
        // that died while `startRequested=true` and schedules a restart —
        // which in turn spawns a Rust-less, Activity-less zombie process
        // that just re-enters onTaskRemoved and halts again, forever.
        //
        // The sequence has to be:
        //   1. stopForeground(STOP_FOREGROUND_REMOVE)
        //        drops the FGS flag + removes the shade notification so
        //        the AM no longer considers us a foreground-sensitive
        //        service that needs to be revived.
        //   2. stopSelf()
        //        flips `startRequested` to false. On the next AM poll
        //        after our process dies the service is just "stopped",
        //        not "crashed → restart".
        //   3. Runtime.halt(0)
        //        hard-exit the whole process (Activity, Rust main loop,
        //        Oboe stream, notification manager — everything).
        try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.N) {
                stopForeground(Service.STOP_FOREGROUND_REMOVE);
            } else {
                stopForeground(true);
            }
            Log.i(TAG, "onTaskRemoved: stopForeground OK");
        } catch (Throwable t) {
            Log.w(TAG, "onTaskRemoved: stopForeground failed", t);
        }
        try {
            stopSelf();
            Log.i(TAG, "onTaskRemoved: stopSelf OK");
        } catch (Throwable t) {
            Log.w(TAG, "onTaskRemoved: stopSelf failed", t);
        }

        Log.i(TAG, "onTaskRemoved → Runtime.halt(0)");
        Runtime.getRuntime().halt(0);
    }

    @Override
    public void onDestroy() {
        Log.i(TAG, "onDestroy pid=" + Process.myPid());
        super.onDestroy();
    }

    @Override
    public void onLowMemory() {
        Log.i(TAG, "onLowMemory");
        super.onLowMemory();
    }

    @Override
    public void onTrimMemory(int level) {
        Log.i(TAG, "onTrimMemory level=" + trimLevelName(level) + " (" + level + ")");
        super.onTrimMemory(level);
    }

    @Override
    public void onConfigurationChanged(Configuration newConfig) {
        Log.i(TAG, "onConfigurationChanged " + newConfig);
        super.onConfigurationChanged(newConfig);
    }

    private static String trimLevelName(int level) {
        switch (level) {
            case ComponentCallbacks2.TRIM_MEMORY_RUNNING_MODERATE: return "RUNNING_MODERATE";
            case ComponentCallbacks2.TRIM_MEMORY_RUNNING_LOW:      return "RUNNING_LOW";
            case ComponentCallbacks2.TRIM_MEMORY_RUNNING_CRITICAL: return "RUNNING_CRITICAL";
            case ComponentCallbacks2.TRIM_MEMORY_UI_HIDDEN:        return "UI_HIDDEN";
            case ComponentCallbacks2.TRIM_MEMORY_BACKGROUND:       return "BACKGROUND";
            case ComponentCallbacks2.TRIM_MEMORY_MODERATE:         return "MODERATE";
            case ComponentCallbacks2.TRIM_MEMORY_COMPLETE:         return "COMPLETE";
            default: return "UNKNOWN";
        }
    }
}
