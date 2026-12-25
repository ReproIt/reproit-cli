// The `env` that a handler gets: the same bindings, with each D1 binding as its recording view.
import { attempt } from '../hooks.ts';
import { type D1Like, isD1, wrapD1 } from './d1.ts';

type Env = Record<PropertyKey, unknown>;

/** True when `env` holds a D1 binding. A getter is not called here, so it counts as one. */
function hasD1(env: Env, names: string[] | undefined): boolean {
  if (names) return names.some((name) => isD1(env[name]));
  for (let at: object | null = env; at && at !== Object.prototype; at = Object.getPrototypeOf(at) as object | null) {
    for (const d of Object.values(Object.getOwnPropertyDescriptors(at))) if (d.get || isD1(d.value)) return true;
  }
  return false;
}

/**
 * A copy of `env` with the same own properties, so that a spread, `Object.keys`, and JSON work. The
 * copy is the target of the proxy, because a proxy must show the fixed properties of its target as
 * they are, and the bindings of a frozen `env` are fixed. The proxy reads all other properties from
 * `env` itself: a getter or a method of its class can need that object as `this`.
 */
function view(env: Env, names: string[] | undefined): Env {
  const views = new WeakMap<object, D1Like>();
  const wrapped = (key: PropertyKey, v: unknown): unknown => {
    if (typeof key !== 'string' || (names && !names.includes(key)) || !isD1(v)) return v;
    const known = views.get(v) ?? wrapD1(key, v);
    views.set(v, known);
    return known;
  };
  const own = Object.getOwnPropertyDescriptors(env) as Record<PropertyKey, PropertyDescriptor>;
  for (const key of Reflect.ownKeys(own)) {
    const d = own[key]!;
    const { get, set } = d;
    if (get) d.get = () => wrapped(key, Reflect.apply(get, env, []));
    if (set) d.set = (v) => { Reflect.apply(set, env, [v]); };
    if ('value' in d) d.value = wrapped(key, d.value);
  }
  const copy = Object.create(Object.getPrototypeOf(env) as object | null, own) as Env;
  if (!Object.isExtensible(env)) Object.preventExtensions(copy);
  const methods = new WeakMap<object, unknown>();
  const out: Env = new Proxy(copy, {
    get(target, key) {
      if (Object.hasOwn(target, key) || Object.hasOwn(own, key)) return Reflect.get(target, key);
      const v = wrapped(key, Reflect.get(env, key, env));
      if (typeof v !== 'function' || key === 'constructor') return v;
      const known = methods.get(v) ?? new Proxy(v, {
        apply: (fn, self, args) => Reflect.apply(fn, self === out ? env : self, args) as unknown,
      });
      methods.set(v, known);
      return known;
    },
  });
  return out;
}

/** `env` itself when it has no D1 binding, and else its view. `env` never changes. */
export function wrapEnv<E>(env: E, names: string[] | undefined): E {
  if (!env || typeof env !== 'object') return env;
  return attempt(() => (hasD1(env as Env, names) ? view(env as Env, names) as E : env), env);
}
