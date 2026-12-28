package com.reproit.jdbc;

import java.net.URLDecoder;
import java.net.URLEncoder;
import java.nio.charset.StandardCharsets;
import java.util.Locale;
import java.util.regex.Matcher;
import java.util.regex.Pattern;

// A JDBC driver for Postgres or MySQL takes no login in front of the host, so it goes into the
// query. A password can hold a raw "@", so the host starts after the last one.
final class JdbcUrl {
    private static final Pattern URL = Pattern.compile(
            "^(?:jdbc:)?(postgres|postgresql|mysql|mariadb)://(?:([^/?#]*)@)?([^/?#@]*)"
                    + "([^?#]*)(?:\\?([^#]*))?$",
            Pattern.CASE_INSENSITIVE);

    private JdbcUrl() {}

    static String of(String url) {
        Matcher parts = url == null ? null : URL.matcher(url);
        if (parts == null || !parts.matches()) {
            return url;
        }
        String scheme = parts.group(1).toLowerCase(Locale.ROOT);
        StringBuilder query = new StringBuilder(parts.group(5) == null ? "" : parts.group(5));
        if (parts.group(2) != null) {
            String[] login = parts.group(2).split(":", 2);
            add(query, "user", login[0]);
            if (login.length == 2) {
                add(query, "password", login[1]);
            }
        }
        return "jdbc:" + (scheme.equals("postgres") ? "postgresql" : scheme) + "://"
                + parts.group(3) + parts.group(4) + (query.isEmpty() ? "" : "?" + query);
    }

    // The login is percent-encoded in a URL, where "+" is itself, and in the query of a driver.
    private static void add(StringBuilder query, String name, String encoded) {
        String value;
        try {
            value = URLDecoder.decode(encoded.replace("+", "%2B"), StandardCharsets.UTF_8);
        } catch (IllegalArgumentException e) {
            // A raw "%" is part of the value.
            value = encoded;
        }
        query.append(query.isEmpty() ? "" : "&").append(name).append('=')
                .append(URLEncoder.encode(value, StandardCharsets.UTF_8));
    }
}
