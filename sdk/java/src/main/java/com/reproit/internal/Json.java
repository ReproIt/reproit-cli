package com.reproit.internal;

import java.math.BigDecimal;
import java.math.BigInteger;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;

/**
 * JSON for the control protocol, with no dependency. A tree is null, Boolean, Number, String, List,
 * or a Map with String keys. Not part of the public API.
 */
public final class Json {
    /** The engine reads at most 127 levels. */
    public static final int MAX_DEPTH = 127;

    private Json() {}

    /** A frame is bigger than its limit. */
    public static final class TooLarge extends RuntimeException {
        private static final long serialVersionUID = 1L;

        TooLarge() {
            super("the JSON is over its size limit", null, false, false);
        }
    }

    /** Writes a tree that this SDK built. Fails with {@link TooLarge} past {@code maxChars}. */
    public static String write(Object tree, int maxChars) {
        StringBuilder out = new StringBuilder(128);
        writeTo(out, tree, maxChars, 0);
        return out.toString();
    }

    private static void writeTo(StringBuilder out, Object value, int max, int depth) {
        if (depth > MAX_DEPTH) {
            throw new IllegalStateException("the JSON is nested too deep");
        }
        if (value == null || value instanceof Boolean) {
            out.append(value);
        } else if (value instanceof String text) {
            quote(out, text, max);
        } else if (value instanceof Double d) {
            // The engine refuses a number with no finite value.
            out.append(Double.isFinite(d) ? d.toString() : "null");
        } else if (value instanceof Number) {
            out.append(value);
        } else if (value instanceof Map<?, ?> map) {
            out.append('{');
            String comma = "";
            for (Map.Entry<?, ?> e : map.entrySet()) {
                out.append(comma);
                quote(out, (String) e.getKey(), max);
                out.append(':');
                writeTo(out, e.getValue(), max, depth + 1);
                comma = ",";
            }
            out.append('}');
        } else if (value instanceof Iterable<?> items) {
            out.append('[');
            String comma = "";
            for (Object item : items) {
                out.append(comma);
                writeTo(out, item, max, depth + 1);
                comma = ",";
            }
            out.append(']');
        } else {
            throw new IllegalStateException("not a JSON value: " + value.getClass().getName());
        }
        if (out.length() > max) {
            throw new TooLarge();
        }
    }

    // A lone surrogate becomes U+FFFD, because the engine refuses an escaped half of a pair.
    private static void quote(StringBuilder out, String text, int max) {
        if (text.length() > max - out.length()) {
            throw new TooLarge();
        }
        out.append('"');
        for (int i = 0; i < text.length(); i++) {
            char c = text.charAt(i);
            switch (c) {
                case '"' -> out.append("\\\"");
                case '\\' -> out.append("\\\\");
                case '\n' -> out.append("\\n");
                case '\r' -> out.append("\\r");
                case '\t' -> out.append("\\t");
                default -> {
                    if (c < 0x20) {
                        out.append(String.format("\\u%04x", (int) c));
                    } else if (!Character.isSurrogate(c)) {
                        out.append(c);
                    } else if (Character.isHighSurrogate(c) && i + 1 < text.length()
                            && Character.isLowSurrogate(text.charAt(i + 1))) {
                        out.append(c).append(text.charAt(++i));
                    } else {
                        out.append('\ufffd');
                    }
                }
            }
        }
        out.append('"');
    }

    /** The number of bytes of {@code text} in UTF-8. */
    public static long utf8Length(String text) {
        long bytes = 0;
        for (int i = 0; i < text.length(); i++) {
            char c = text.charAt(i);
            if (c < 0x80) {
                bytes += 1;
            } else if (c < 0x800) {
                bytes += 2;
            } else if (Character.isHighSurrogate(c) && i + 1 < text.length()
                    && Character.isLowSurrogate(text.charAt(i + 1))) {
                bytes += 4;
                i++;
            } else {
                bytes += 3;
            }
        }
        return bytes;
    }

    /** The UTF-8 bytes of a line. */
    public static byte[] utf8(String text) {
        return text.getBytes(StandardCharsets.UTF_8);
    }

    /** Reads one JSON document. */
    public static Object parse(String text) {
        Parser parser = new Parser(text);
        Object value = parser.value(0);
        parser.space();
        if (parser.at != text.length()) {
            throw parser.bad();
        }
        return value;
    }

    private static final class Parser {
        private final String text;
        private int at;

        Parser(String text) {
            this.text = text;
        }

        IllegalArgumentException bad() {
            return new IllegalArgumentException("bad JSON at offset " + at);
        }

        void space() {
            while (at < text.length() && " \t\r\n".indexOf(text.charAt(at)) >= 0) {
                at++;
            }
        }

        private char peek() {
            space();
            if (at >= text.length()) {
                throw bad();
            }
            return text.charAt(at);
        }

        private boolean take(char c) {
            if (peek() != c) {
                return false;
            }
            at++;
            return true;
        }

        private void expect(char c) {
            if (!take(c)) {
                throw bad();
            }
        }

        Object value(int depth) {
            if (depth > MAX_DEPTH) {
                throw bad();
            }
            char c = peek();
            if (c == '{') {
                at++;
                Map<String, Object> map = new LinkedHashMap<>();
                if (take('}')) {
                    return map;
                }
                do {
                    String key = string();
                    expect(':');
                    map.put(key, value(depth + 1));
                } while (take(','));
                expect('}');
                return map;
            }
            if (c == '[') {
                at++;
                List<Object> list = new ArrayList<>();
                if (take(']')) {
                    return list;
                }
                do {
                    list.add(value(depth + 1));
                } while (take(','));
                expect(']');
                return list;
            }
            if (c == '"') {
                return string();
            }
            for (String word : new String[] {"true", "false", "null"}) {
                if (text.startsWith(word, at)) {
                    at += word.length();
                    return word.equals("null") ? null : Boolean.valueOf(word);
                }
            }
            return number();
        }

        private Object number() {
            int start = at;
            while (at < text.length() && "+-0123456789.eE".indexOf(text.charAt(at)) >= 0) {
                at++;
            }
            String number = text.substring(start, at);
            // A very long number costs quadratic time to read.
            if (number.isEmpty() || number.length() > 1000) {
                throw bad();
            }
            if (number.indexOf('.') >= 0 || number.indexOf('e') >= 0 || number.indexOf('E') >= 0) {
                return new BigDecimal(number);
            }
            BigInteger whole = new BigInteger(number);
            return whole.bitLength() < 64 ? (Object) whole.longValue() : whole;
        }

        private String string() {
            expect('"');
            StringBuilder out = new StringBuilder();
            while (at < text.length()) {
                char c = text.charAt(at++);
                if (c == '"') {
                    return out.toString();
                }
                if (c != '\\') {
                    out.append(c);
                    continue;
                }
                if (at >= text.length()) {
                    break;
                }
                char e = text.charAt(at++);
                switch (e) {
                    case 'b' -> out.append('\b');
                    case 'f' -> out.append('\f');
                    case 'n' -> out.append('\n');
                    case 'r' -> out.append('\r');
                    case 't' -> out.append('\t');
                    case 'u' -> {
                        if (at + 4 > text.length()) {
                            throw bad();
                        }
                        out.append((char) Integer.parseInt(text, at, at + 4, 16));
                        at += 4;
                    }
                    case '"', '\\', '/' -> out.append(e);
                    default -> throw bad();
                }
            }
            throw bad();
        }
    }
}
