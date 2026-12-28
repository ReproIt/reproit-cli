package com.reproit.internal;

import java.lang.reflect.Array;
import java.lang.reflect.Field;
import java.lang.reflect.Modifier;
import java.lang.reflect.Proxy;
import java.lang.reflect.RecordComponent;
import java.math.BigDecimal;
import java.math.BigInteger;
import java.net.URI;
import java.time.ZoneId;
import java.time.temporal.Temporal;
import java.time.temporal.TemporalAmount;
import java.util.ArrayList;
import java.util.Base64;
import java.util.Collection;
import java.util.IdentityHashMap;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Optional;
import java.util.OptionalDouble;
import java.util.OptionalInt;
import java.util.OptionalLong;
import java.util.UUID;

/**
 * Copies a value of the app to a JSON tree. A copy never throws into the app, never waits, and
 * never reads what can be read only once. Not part of the public API.
 */
public final class Values {
    /** The most nested arrays and objects of one recorded value. */
    public static final int MAX_DEPTH = 100;
    private static final int MAX_NODES = 500_000;
    private static final int MAX_CHARS = 8 * 1024 * 1024;

    /** The only key of the object that stands for a value that was not recorded. */
    private static final String UNRECORDED = "reproit_unrecorded";

    /** Why a value has no copy. */
    public static final class Refused extends Exception {
        private static final long serialVersionUID = 1L;

        Refused(String why) {
            super(why, null, false, false);
        }
    }

    private final IdentityHashMap<Object, Boolean> path = new IdentityHashMap<>();
    private int nodes;
    private int chars;

    private Values() {}

    /** The JSON tree of a value. */
    public static Object copy(Object value) throws Refused {
        try {
            return new Values().tree(value, 0);
        } catch (Refused e) {
            throw e;
        } catch (Throwable e) {
            // A getter, a Map, or a Collection of the app can throw any type.
            Safe.check(e);
            throw new Refused("reading it failed with " + e.getClass().getName());
        }
    }

    /** What a capture holds in the place of a value, so a replay can tell it from a null. */
    public static Map<String, Object> marker(String why) {
        Map<String, Object> marker = new LinkedHashMap<>();
        marker.put(UNRECORDED, why);
        return marker;
    }

    /** Why the value in this place was not recorded, or null for a recorded value. */
    public static String unrecorded(Object tree) {
        return tree instanceof Map<?, ?> map && map.size() == 1
                && map.get(UNRECORDED) instanceof String why ? why : null;
    }

    private String text(String text) throws Refused {
        chars += text.length();
        if (chars > MAX_CHARS) {
            throw new Refused("it is too large");
        }
        return text;
    }

    private Object tree(Object value, int depth) throws Exception {
        if (++nodes > MAX_NODES) {
            throw new Refused("it is too large");
        }
        if (value == null || value instanceof Boolean) {
            return value;
        }
        if (value instanceof CharSequence || value instanceof Character) {
            return text(value.toString());
        }
        if (value instanceof Number number) {
            return number(number);
        }
        if (value instanceof Enum<?> constant) {
            return constant.name();
        }
        if (value instanceof UUID || value instanceof Temporal || value instanceof TemporalAmount
                || value instanceof ZoneId || value instanceof URI) {
            return text(value.toString());
        }
        if (value instanceof java.util.Date date) {
            return java.time.Instant.ofEpochMilli(date.getTime()).toString();
        }
        if (value instanceof byte[] bytes) {
            if (bytes.length > MAX_CHARS / 2) {
                throw new Refused("it is too large");
            }
            return text(Base64.getEncoder().encodeToString(bytes));
        }
        if (value instanceof char[] letters) {
            return text(new String(letters));
        }
        if (value instanceof Optional<?> optional) {
            return tree(optional.orElse(null), depth);
        }
        if (value instanceof OptionalInt o) {
            return o.isPresent() ? (Object) (long) o.getAsInt() : null;
        }
        if (value instanceof OptionalLong o) {
            return o.isPresent() ? (Object) o.getAsLong() : null;
        }
        if (value instanceof OptionalDouble o) {
            return o.isPresent() ? number(o.getAsDouble()) : null;
        }
        if (depth >= MAX_DEPTH) {
            throw new Refused("it is nested deeper than " + MAX_DEPTH + " levels");
        }
        if (path.put(value, Boolean.TRUE) != null) {
            throw new Refused("it holds itself");
        }
        try {
            return container(value, depth + 1);
        } finally {
            path.remove(value);
        }
    }

    private Object number(Number value) throws Refused {
        if (value instanceof Double || value instanceof Float) {
            double d = value.doubleValue();
            if (!Double.isFinite(d)) {
                throw new Refused("it has no finite JSON form");
            }
            // The shortest text of a float, not the digits of its double.
            return value instanceof Float ? Double.parseDouble(value.toString()) : d;
        }
        if (value instanceof BigDecimal || value instanceof BigInteger big && big.bitLength() > 63) {
            // Text keeps each digit, which a JSON number would not.
            if (value instanceof BigDecimal decimal && Math.abs((long) decimal.scale()) > 10_000
                    || value instanceof BigInteger wide && wide.bitLength() > 40_000) {
                throw new Refused("it is too large");
            }
            return text(value.toString());
        }
        String type = value.getClass().getName();
        if (!type.startsWith("java.")) {
            throw new Refused("it is a number class of its own");
        }
        return value.longValue();
    }

    private Object container(Object value, int depth) throws Exception {
        if (value instanceof Map<?, ?> map) {
            Map<String, Object> out = new LinkedHashMap<>();
            for (Map.Entry<?, ?> e : map.entrySet()) {
                Object key = e.getKey();
                if (!(key instanceof String || key instanceof Number || key instanceof Enum<?>
                        || key instanceof UUID)) {
                    throw new Refused("a map key is not a string");
                }
                String name = key instanceof Enum<?> c ? c.name() : key.toString();
                out.put(text(name), tree(e.getValue(), depth));
            }
            return out;
        }
        if (value instanceof Collection<?> items) {
            List<Object> out = new ArrayList<>();
            for (Object item : items) {
                out.add(tree(item, depth));
            }
            return out;
        }
        Class<?> type = value.getClass();
        if (type.isArray()) {
            List<Object> out = new ArrayList<>();
            int length = Array.getLength(value);
            for (int i = 0; i < length; i++) {
                out.add(tree(Array.get(value, i), depth));
            }
            return out;
        }
        if (type.isRecord()) {
            Map<String, Object> out = new LinkedHashMap<>();
            for (RecordComponent component : type.getRecordComponents()) {
                component.getAccessor().setAccessible(true);
                out.put(component.getName(), tree(component.getAccessor().invoke(value), depth));
            }
            return out;
        }
        if (type.isSynthetic() || type.isHidden() || Proxy.isProxyClass(type)) {
            throw new Refused("it is a function or a proxy");
        }
        Map<String, Object> out = new LinkedHashMap<>();
        for (Field field : fields(type)) {
            out.put(field.getName(), tree(field.get(value), depth));
        }
        return out;
    }

    // The instance state of a class of the app, with that of its superclasses.
    static List<Field> fields(Class<?> type) throws Refused {
        List<Field> out = new ArrayList<>();
        for (Class<?> at = type; at != null && at != Object.class; at = at.getSuperclass()) {
            String name = at.getName();
            if (name.startsWith("java.") || name.startsWith("javax.") || name.startsWith("jdk.")
                    || name.startsWith("sun.")) {
                // A stream, a future, a thread, or a lock is not data.
                throw new Refused("it is a " + name);
            }
            for (Field field : at.getDeclaredFields()) {
                int m = field.getModifiers();
                if (Modifier.isStatic(m) || Modifier.isTransient(m) || field.isSynthetic()) {
                    continue;
                }
                if (out.stream().anyMatch(f -> f.getName().equals(field.getName()))) {
                    throw new Refused("two fields have the name " + field.getName());
                }
                field.setAccessible(true);
                out.add(field);
            }
        }
        return out;
    }
}
