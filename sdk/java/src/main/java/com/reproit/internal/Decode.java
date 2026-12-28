package com.reproit.internal;

import java.lang.reflect.Array;
import java.lang.reflect.Constructor;
import java.lang.reflect.Field;
import java.lang.reflect.GenericArrayType;
import java.lang.reflect.ParameterizedType;
import java.lang.reflect.RecordComponent;
import java.lang.reflect.Type;
import java.lang.reflect.TypeVariable;
import java.lang.reflect.WildcardType;
import java.math.BigDecimal;
import java.math.BigInteger;
import java.net.URI;
import java.time.Instant;
import java.time.ZoneId;
import java.time.temporal.Temporal;
import java.time.temporal.TemporalAmount;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Base64;
import java.util.Collection;
import java.util.Deque;
import java.util.LinkedHashMap;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Map;
import java.util.Optional;
import java.util.Queue;
import java.util.Set;
import java.util.SortedMap;
import java.util.SortedSet;
import java.util.TreeMap;
import java.util.TreeSet;
import java.util.UUID;

/** Builds a value of a type from a recorded JSON tree. Not part of the public API. */
public final class Decode {
    private Decode() {}

    /** The recorded value does not fit the type. */
    public static final class Unfit extends Exception {
        private static final long serialVersionUID = 1L;

        Unfit() {
            super("the recorded value does not fit its type", null, false, false);
        }
    }

    /** The value, or {@link Unfit} when it does not fit or a constructor of the app fails. */
    public static Object value(Object tree, Type type) throws Unfit {
        try {
            return decode(tree, type);
        } catch (Unfit e) {
            throw e;
        } catch (Throwable e) {
            Safe.check(e);
            throw new Unfit();
        }
    }

    /** The class of a type, or Object for a type variable or a wildcard. */
    public static Class<?> raw(Type type) {
        if (type instanceof Class<?> c) {
            return c;
        }
        if (type instanceof ParameterizedType p) {
            return raw(p.getRawType());
        }
        if (type instanceof GenericArrayType a) {
            return Array.newInstance(raw(a.getGenericComponentType()), 0).getClass();
        }
        if (type instanceof WildcardType w) {
            return raw(w.getUpperBounds()[0]);
        }
        return type instanceof TypeVariable<?> v ? raw(v.getBounds()[0]) : Object.class;
    }

    /** A type argument of a type, or Object. */
    public static Type argument(Type type, int index) {
        return type instanceof ParameterizedType p && index < p.getActualTypeArguments().length
                ? p.getActualTypeArguments()[index] : Object.class;
    }

    private static Object decode(Object tree, Type type) throws Exception {
        Class<?> raw = raw(type);
        if (raw == Optional.class) {
            return Optional.ofNullable(decode(tree, argument(type, 0)));
        }
        if (tree == null) {
            if (raw.isPrimitive()) {
                throw new Unfit();
            }
            return null;
        }
        if (raw == Object.class) {
            return natural(tree);
        }
        if (raw == boolean.class || raw == Boolean.class) {
            return cast(Boolean.class, tree);
        }
        if (raw == String.class || raw == CharSequence.class) {
            return cast(String.class, tree);
        }
        if (raw == char.class || raw == Character.class) {
            String text = cast(String.class, tree);
            if (text.length() != 1) {
                throw new Unfit();
            }
            return text.charAt(0);
        }
        if (raw.isPrimitive() || Number.class.isAssignableFrom(raw)) {
            return number(tree, raw);
        }
        if (raw.isEnum()) {
            String name = cast(String.class, tree);
            for (Object constant : raw.getEnumConstants()) {
                if (((Enum<?>) constant).name().equals(name)) {
                    return constant;
                }
            }
            throw new Unfit();
        }
        if (raw == byte[].class) {
            return Base64.getDecoder().decode(cast(String.class, tree));
        }
        if (raw == char[].class) {
            return cast(String.class, tree).toCharArray();
        }
        if (raw.isArray()) {
            List<?> list = cast(List.class, tree);
            Type item = type instanceof GenericArrayType a
                    ? a.getGenericComponentType() : raw.getComponentType();
            Object array = Array.newInstance(raw.getComponentType(), list.size());
            for (int i = 0; i < list.size(); i++) {
                Array.set(array, i, decode(list.get(i), item));
            }
            return array;
        }
        if (Collection.class.isAssignableFrom(raw)) {
            Collection<Object> out = collection(raw);
            for (Object item : cast(List.class, tree)) {
                out.add(decode(item, argument(type, 0)));
            }
            return out;
        }
        if (Map.class.isAssignableFrom(raw)) {
            Map<Object, Object> out = map(raw);
            for (Map.Entry<?, ?> e : ((Map<?, ?>) cast(Map.class, tree)).entrySet()) {
                out.put(key((String) e.getKey(), raw(argument(type, 0))),
                        decode(e.getValue(), argument(type, 1)));
            }
            return out;
        }
        if (raw == UUID.class) {
            return UUID.fromString(cast(String.class, tree));
        }
        if (raw == URI.class) {
            return URI.create(cast(String.class, tree));
        }
        if (raw == java.util.Date.class) {
            return java.util.Date.from(Instant.parse(cast(String.class, tree)));
        }
        if (raw == java.sql.Timestamp.class) {
            return java.sql.Timestamp.from(Instant.parse(cast(String.class, tree)));
        }
        if (raw == ZoneId.class) {
            return ZoneId.of(cast(String.class, tree));
        }
        if (Temporal.class.isAssignableFrom(raw) || TemporalAmount.class.isAssignableFrom(raw)
                || raw.getName().startsWith("java.time.")) {
            return raw.getMethod("parse", CharSequence.class).invoke(null, tree);
        }
        return object(cast(Map.class, tree), raw);
    }

    private static <T> T cast(Class<T> type, Object tree) throws Unfit {
        if (!type.isInstance(tree)) {
            throw new Unfit();
        }
        return type.cast(tree);
    }

    // A tree as plain collections, with the number types of the app.
    private static Object natural(Object tree) {
        if (tree instanceof Map<?, ?> map) {
            Map<Object, Object> out = new LinkedHashMap<>();
            map.forEach((k, v) -> out.put(k, natural(v)));
            return out;
        }
        if (tree instanceof List<?> list) {
            List<Object> out = new ArrayList<>(list.size());
            list.forEach(v -> out.add(natural(v)));
            return out;
        }
        if (tree instanceof BigDecimal d) {
            return d.doubleValue();
        }
        if (tree instanceof Long l && l == l.intValue()) {
            return l.intValue();
        }
        return tree;
    }

    private static Object number(Object tree, Class<?> raw) throws Unfit {
        if (raw == BigDecimal.class || raw == BigInteger.class) {
            if (!(tree instanceof Number || tree instanceof String)) {
                throw new Unfit();
            }
            BigDecimal exact = new BigDecimal(tree.toString());
            if (raw == BigDecimal.class) {
                return exact;
            }
            if (Math.abs((long) exact.scale()) > 10_000) {
                throw new Unfit();
            }
            return exact.toBigIntegerExact();
        }
        if (!(tree instanceof Number number)) {
            throw new Unfit();
        }
        BigDecimal exact = new BigDecimal(number.toString());
        if (raw == double.class || raw == Double.class || raw == Number.class) {
            return exact.doubleValue();
        }
        if (raw == float.class || raw == Float.class) {
            return exact.floatValue();
        }
        if (raw == int.class || raw == Integer.class) {
            return exact.intValueExact();
        }
        if (raw == long.class || raw == Long.class) {
            return exact.longValueExact();
        }
        if (raw == short.class || raw == Short.class) {
            return exact.shortValueExact();
        }
        if (raw == byte.class || raw == Byte.class) {
            return exact.byteValueExact();
        }
        if (raw == java.util.concurrent.atomic.AtomicInteger.class) {
            return new java.util.concurrent.atomic.AtomicInteger(exact.intValueExact());
        }
        if (raw == java.util.concurrent.atomic.AtomicLong.class) {
            return new java.util.concurrent.atomic.AtomicLong(exact.longValueExact());
        }
        throw new Unfit();
    }

    @SuppressWarnings("unchecked")
    private static Collection<Object> collection(Class<?> raw) throws Exception {
        if (!raw.isInterface()) {
            return (Collection<Object>) construct(raw);
        }
        if (raw.isAssignableFrom(ArrayList.class)) {
            return new ArrayList<>();
        }
        if (raw == Set.class) {
            return new LinkedHashSet<>();
        }
        if (raw == SortedSet.class || raw == java.util.NavigableSet.class) {
            return new TreeSet<>();
        }
        if (raw == Queue.class || raw == Deque.class) {
            return new ArrayDeque<>();
        }
        throw new Unfit();
    }

    @SuppressWarnings("unchecked")
    private static Map<Object, Object> map(Class<?> raw) throws Exception {
        if (!raw.isInterface()) {
            return (Map<Object, Object>) construct(raw);
        }
        if (raw == Map.class) {
            return new LinkedHashMap<>();
        }
        if (raw == SortedMap.class || raw == java.util.NavigableMap.class) {
            return new TreeMap<>();
        }
        if (raw == java.util.concurrent.ConcurrentMap.class) {
            return new java.util.concurrent.ConcurrentHashMap<>();
        }
        throw new Unfit();
    }

    private static Object key(String name, Class<?> type) throws Exception {
        if (type == Object.class || type == String.class) {
            return name;
        }
        if (type == Integer.class) {
            return Integer.valueOf(name);
        }
        if (type == Long.class) {
            return Long.valueOf(name);
        }
        return decode(name, type);
    }

    private static Object construct(Class<?> raw) throws Exception {
        Constructor<?> constructor = raw.getDeclaredConstructor();
        constructor.setAccessible(true);
        return constructor.newInstance();
    }

    private static Object object(Map<?, ?> tree, Class<?> raw) throws Exception {
        if (raw.isRecord()) {
            RecordComponent[] components = raw.getRecordComponents();
            Class<?>[] types = new Class<?>[components.length];
            Object[] arguments = new Object[components.length];
            if (tree.size() != components.length) {
                throw new Unfit();
            }
            for (int i = 0; i < components.length; i++) {
                String name = components[i].getName();
                if (!tree.containsKey(name)) {
                    throw new Unfit();
                }
                types[i] = components[i].getType();
                arguments[i] = decode(tree.get(name), components[i].getGenericType());
            }
            Constructor<?> constructor = raw.getDeclaredConstructor(types);
            constructor.setAccessible(true);
            return constructor.newInstance(arguments);
        }
        List<Field> fields = Values.fields(raw);
        if (tree.size() != fields.size()) {
            throw new Unfit();
        }
        Object out = construct(raw);
        for (Field field : fields) {
            if (!tree.containsKey(field.getName())) {
                throw new Unfit();
            }
            field.set(out, decode(tree.get(field.getName()), field.getGenericType()));
        }
        return out;
    }
}
