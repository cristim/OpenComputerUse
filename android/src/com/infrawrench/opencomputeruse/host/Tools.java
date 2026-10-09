package com.infrawrench.opencomputeruse.host;

import android.content.ComponentName;
import android.content.Context;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.content.pm.ResolveInfo;
import android.media.AudioManager;
import android.view.accessibility.AccessibilityNodeInfo;
import android.view.accessibility.AccessibilityWindowInfo;

import org.json.JSONArray;
import org.json.JSONObject;

import java.security.SecureRandom;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;

/**
 * The computer-use tools on this phone: the desktop's tools, with the same
 * names, arguments and answers (src/tools.rs), for the phone's own screen.
 * A {@link Client} is one connecting device's view: the sessions it starts
 * are its own, and end when it goes away.
 */
final class Tools {
    private Tools() {
    }

    /** A tool's answer: text, and maybe a picture. */
    static final class Output {
        final String text;
        final Screen.Shot image;

        Output(String text, Screen.Shot image) {
            this.text = text;
            this.image = image;
        }
    }

    /** One app being driven. */
    static final class Session {
        String id;
        String app;
        String label;
        List<Tree.Element> elements = new ArrayList<>();
    }

    /** One device's sessions. */
    static final class Client {
        final Map<String, Session> sessions = new LinkedHashMap<>();
        int next = 1;

