package reproit

import (
	"net"
	"net/http"
	"net/url"
	"os"
	"reflect"
	"strings"
)

type transport struct{ base http.RoundTripper }

// Transport adds x-reproit-op to each request whose context is in an operation, and the trace
// headers for hosts in REPROIT_INTERNAL_HOSTS. A nil base is http.DefaultTransport. Build it once
// and share it, as every http.Client.
//
// Go never sends a request for localhost through HTTP_PROXY. While `reproit` runs, Transport
// changes this for a base that takes its proxy from the environment, so that replay also answers
// calls to a local service.
func Transport(base http.RoundTripper) http.RoundTripper {
	if base == nil {
		base = http.DefaultTransport
	}
	if t, ok := base.(*http.Transport); ok && Active() && fromEnvironment(t.Proxy) {
		copied := t.Clone()
		copied.Proxy = proxyFor(os.Getenv)
		base = copied
	}
	return &transport{base: base}
}

func fromEnvironment(proxy func(*http.Request) (*url.URL, error)) bool {
	return proxy != nil &&
		reflect.ValueOf(proxy).Pointer() == reflect.ValueOf(http.ProxyFromEnvironment).Pointer()
}

// proxyFor is the proxy of the environment, also for loopback hosts. NO_PROXY still applies.
func proxyFor(getenv func(string) string) func(*http.Request) (*url.URL, error) {
	first := func(names ...string) string {
		for _, n := range names {
			if v := getenv(n); v != "" {
				return v
			}
		}
		return ""
	}
	parse := func(raw string) *url.URL {
		if raw != "" && !strings.Contains(raw, "://") {
			raw = "http://" + raw
		}
		u, err := url.Parse(raw)
		if err != nil || u.Host == "" {
			return nil
		}
		return u
	}
	plain := parse(first("HTTP_PROXY", "http_proxy"))
	secure := parse(first("HTTPS_PROXY", "https_proxy"))
	skip := strings.Split(strings.ToLower(first("NO_PROXY", "no_proxy")), ",")
	return func(r *http.Request) (*url.URL, error) {
		proxy := plain
		if r.URL.Scheme == "https" {
			proxy = secure
		}
		if proxy == nil || r.URL.Host == proxy.Host || excluded(r.URL, skip) {
			return nil, nil
		}
		return proxy, nil
	}
}

func excluded(u *url.URL, entries []string) bool {
	host := strings.ToLower(u.Hostname())
	for _, e := range entries {
		e = strings.TrimSpace(e)
		if h, port, err := net.SplitHostPort(e); err == nil {
			if port != u.Port() {
				continue
			}
			e = h
		}
		domain := strings.TrimPrefix(e, "*")
		switch {
		case e == "":
		case e == "*", e == host, strings.TrimPrefix(domain, ".") == host:
			return true
		case strings.HasSuffix(host, "."+strings.TrimPrefix(domain, ".")):
			return true
		}
	}
	return false
}

func (t *transport) RoundTrip(r *http.Request) (*http.Response, error) {
	headers := OutboundHeaders(r.Context(), r.URL)
	if headers == nil {
		return t.base.RoundTrip(r)
	}
	// A RoundTripper must not change the request of its caller.
	copied := r.Clone(r.Context())
	if copied.Header == nil {
		copied.Header = http.Header{}
	}
	for name, v := range headers {
		copied.Header.Set(name, v)
	}
	return t.base.RoundTrip(copied)
}

// CloseIdleConnections lets http.Client.CloseIdleConnections reach the base.
func (t *transport) CloseIdleConnections() {
	if c, ok := t.base.(interface{ CloseIdleConnections() }); ok {
		c.CloseIdleConnections()
	}
}
