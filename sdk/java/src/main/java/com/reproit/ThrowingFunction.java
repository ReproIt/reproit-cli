package com.reproit;

/** A function that can throw a checked exception. */
@FunctionalInterface
public interface ThrowingFunction<A, T, X extends Throwable> {
    T apply(A argument) throws X;
}
