package com.reproit;

/** A supplier that can throw a checked exception. */
@FunctionalInterface
public interface ThrowingSupplier<T, X extends Throwable> {
    T get() throws X;
}
