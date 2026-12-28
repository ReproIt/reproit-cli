package com.reproit.internal;

import java.util.ArrayList;
import java.util.List;
import java.util.function.Supplier;

// One kind of tick: record keeps the values, replay serves them in order.
final class Lane<T> {
    // The engine refuses a capture over 100000 ticks. One more is kept so it sees the overflow.
    static final int MAX_TICKS = 100_001;

    private final List<T> input;
    private final List<T> recorded = new ArrayList<>();
    private int served;

    Lane(List<T> input) {
        this.input = input;
    }

    List<T> recorded() {
        return recorded;
    }

    T next(Supplier<T> real, Supplier<T> exhausted) {
        if (input != null) {
            return served < input.size() ? input.get(served++) : exhausted.get();
        }
        T value = real.get();
        if (recorded.size() < MAX_TICKS) {
            recorded.add(value);
        }
        return value;
    }
}
