package com.esound.rs;

import android.app.ActivityManager;
import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.content.BroadcastReceiver;
import android.content.ComponentName;
import android.content.Context;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.content.res.Configuration;
import android.os.Build;
import android.util.Log;

import org.json.JSONException;
import org.json.JSONObject;

import java.io.File;
import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.util.Locale;

/**
 * Brings the user back after an update. Android ends the app for it, and tells
 * the new version as soon as that is in place.
 *
 * Up to Android 9 the app opens by itself. After that an app in the background
 * must not, so there is a notification to tap. Android 17 opens the app itself
 * if it was on the screen.
 */
public class UpdateReceiver extends BroadcastReceiver {
    private static final String CHANNEL = "update";
    /** Shows that an app is being updated, in the place of the app. */
    private static final String SYSTEM = "com.android.systemui";
    private static final int NOTIFICATION_ID = 1338;

    @Override
    public void onReceive(Context context, Intent intent) {
        if (!Intent.ACTION_MY_PACKAGE_REPLACED.equals(intent.getAction())
                || !isOwnDoing(context)) {
            return;
        }
        ActivityManager activities = context.getSystemService(ActivityManager.class);
        for (ActivityManager.AppTask task : activities.getAppTasks()) {
            ComponentName top = task.getTaskInfo().topActivity;
            if (top == null) {
                continue; // Only an entry in the list of recent apps.
            }
            String owner = top.getPackageName();
            if (owner.equals(context.getPackageName()) || owner.equals(SYSTEM)) {
                return; // The app is open, or Android is about to open it.
            }
            // The settings, where versions before 0.6.0 left the user. The icon
            // of the app would lead there again.
            task.finishAndRemoveTask();
        }
        Intent open = context.getPackageManager()
                .getLaunchIntentForPackage(context.getPackageName());
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) {
            context.startActivity(open);
        } else {
            notify(context, open);
        }
    }

    /** Whoever installs the app from elsewhere is told by the one who does it. */
    private static boolean isOwnDoing(Context context) {
        PackageManager packages = context.getPackageManager();
        String own = context.getPackageName();
        try {
            return own.equals(Build.VERSION.SDK_INT >= Build.VERSION_CODES.R
                    ? packages.getInstallSourceInfo(own).getInitiatingPackageName()
                    : packages.getInstallerPackageName(own));
        } catch (PackageManager.NameNotFoundException e) {
            return false;
        }
    }

    /**
     * The app, with the texts in {@code res} in the language that the user chose
     * there. Nobody else could tell: after an update, the app does not run yet.
     */
    static Context speaking(Context context) {
        File library = new File(context.getFilesDir(), "library.json");
        try {
            byte[] saved = Files.readAllBytes(library.toPath());
            String language = new JSONObject(new String(saved, StandardCharsets.UTF_8))
                    .optString("language");
            if (!language.isEmpty()) {
                Configuration spoken = new Configuration();
                spoken.setLocale(new Locale(language));
                return context.createConfigurationContext(spoken);
            }
        } catch (IOException | JSONException e) {
            Log.w("esound_rs", "no language: " + e);
        }
        return context;
    }

    private static void notify(Context context, Intent open) {
        Context texts = speaking(context);
        NotificationManager manager = context.getSystemService(NotificationManager.class);
        // Only an important one shows up on its own. The user waits for it, so
        // it needs no sound.
        NotificationChannel channel = new NotificationChannel(CHANNEL,
                texts.getString(R.string.updates), NotificationManager.IMPORTANCE_HIGH);
        channel.setSound(null, null);
        manager.createNotificationChannel(channel);
        manager.notify(NOTIFICATION_ID, new Notification.Builder(context, CHANNEL)
                .setSmallIcon(R.drawable.ic_notification)
                .setContentTitle(texts.getString(R.string.update_done))
                .setContentText(texts.getString(R.string.update_open))
                .setContentIntent(PendingIntent.getActivity(
                        context, 0, open, PendingIntent.FLAG_IMMUTABLE))
                .setAutoCancel(true)
                .build());
    }

    /** The user is back. */
    static void clear(Context context) {
        context.getSystemService(NotificationManager.class).cancel(NOTIFICATION_ID);
    }
}
