package com.reproit.http;

import com.reproit.Reproit;
import com.reproit.internal.Control;
import com.reproit.internal.Safe;
import java.io.IOException;
import java.io.InputStream;
import java.net.InetSocketAddress;
import java.net.Proxy;
import java.net.ProxySelector;
import java.net.SocketAddress;
import java.net.URI;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.nio.file.Files;
import java.nio.file.Path;
import java.security.GeneralSecurityException;
import java.security.KeyStore;
import java.security.KeyStoreException;
import java.security.cert.Certificate;
import java.security.cert.CertificateFactory;
import java.util.List;
import java.util.Map;
import javax.net.ssl.SSLContext;
import javax.net.ssl.TrustManager;
import javax.net.ssl.TrustManagerFactory;
import javax.net.ssl.X509TrustManager;

/** Helpers for {@code java.net.http}. */
public final class ReproitHttp {
    private ReproitHttp() {}

    /**
     * A builder for a client that records: it goes through {@code HTTP_PROXY}, and trusts the CA
     * of {@code SSL_CERT_FILE}. The JDK reads neither variable by itself. Wrap the client that it
     * builds with {@link ReproitHttpClient#wrap}.
     */
    public static HttpClient.Builder newBuilder() {
        HttpClient.Builder builder = HttpClient.newBuilder();
        Control control = Control.get();
        if (!control.enabled()) {
            return builder;
        }
        ProxySelector proxy = proxySelector();
        if (proxy != null) {
            // The proxy takes no upgrade from HTTP/1.1 to HTTP/2.
            builder.proxy(proxy).version(HttpClient.Version.HTTP_1_1);
        }
        SSLContext trust = sslContext();
        if (trust != null) {
            builder.sslContext(trust);
        }
        return builder;
    }

    /** The proxy of {@code HTTP_PROXY} and {@code HTTPS_PROXY}, or null when neither is set. */
    public static ProxySelector proxySelector() {
        Control control = Control.get();
        InetSocketAddress http = address(control.environment("HTTP_PROXY"));
        InetSocketAddress https = address(control.environment("HTTPS_PROXY"));
        if (http == null && https == null) {
            return null;
        }
        String except = control.environment("NO_PROXY");
        return new ProxySelector() {
            @Override
            public List<Proxy> select(URI uri) {
                InetSocketAddress to = "https".equalsIgnoreCase(uri.getScheme()) ? https : http;
                if (to == null || excluded(uri.getHost(), except)) {
                    return List.of(Proxy.NO_PROXY);
                }
                return List.of(new Proxy(Proxy.Type.HTTP, to));
            }

            @Override
            public void connectFailed(URI uri, SocketAddress address, IOException error) {
                // The request fails with this error.
            }
        };
    }

    private static InetSocketAddress address(String url) {
        if (url == null || url.isEmpty()) {
            return null;
        }
        try {
            URI uri = URI.create(url.contains("://") ? url : "http://" + url);
            return InetSocketAddress.createUnresolved(uri.getHost(),
                    uri.getPort() < 0 ? 80 : uri.getPort());
        } catch (IllegalArgumentException | NullPointerException e) {
            Safe.warn("a proxy variable is not a URL");
            return null;
        }
    }

    private static boolean excluded(String host, String list) {
        if (host == null || list == null) {
            return false;
        }
        for (String entry : list.split(",")) {
            String e = entry.trim();
            if (e.equals("*") || (!e.isEmpty() && (host.equalsIgnoreCase(e)
                    || host.toLowerCase(java.util.Locale.ROOT).endsWith(
                            (e.startsWith(".") ? e : "." + e)
                                    .toLowerCase(java.util.Locale.ROOT))))) {
                return true;
            }
        }
        return false;
    }

    /**
     * A context with {@link #trustManager} for a client such as OkHttp or Apache HttpClient, or
     * null without {@code reproit}.
     */
    public static SSLContext sslContext() {
        X509TrustManager trust = trustManager();
        if (trust == null) {
            return null;
        }
        try {
            SSLContext context = SSLContext.getInstance("TLS");
            context.init(null, new TrustManager[] {trust}, null);
            return context;
        } catch (GeneralSecurityException e) {
            Safe.warn("no TLS context was made, so HTTPS calls can fail: "
                    + e.getClass().getName());
            return null;
        }
    }

    /**
     * Trusts the CAs of {@code SSL_CERT_FILE}, which are the system roots and the local CA of the
     * proxy. Null without {@code reproit}: the client then keeps its own trust.
     */
    public static X509TrustManager trustManager() {
        Control control = Control.get();
        String file = control.enabled() ? control.environment("SSL_CERT_FILE") : null;
        if (file == null || file.isEmpty()) {
            return null;
        }
        try (InputStream in = Files.newInputStream(Path.of(file))) {
            KeyStore store = KeyStore.getInstance(KeyStore.getDefaultType());
            store.load(null, null);
            int at = 0;
            for (Certificate cert : CertificateFactory.getInstance("X.509")
                    .generateCertificates(in)) {
                store.setCertificateEntry("reproit-" + at++, cert);
            }
            TrustManagerFactory trust = TrustManagerFactory.getInstance(
                    TrustManagerFactory.getDefaultAlgorithm());
            trust.init(store);
            for (TrustManager manager : trust.getTrustManagers()) {
                if (manager instanceof X509TrustManager x509) {
                    return x509;
                }
            }
            throw new KeyStoreException("no X.509 trust manager");
        } catch (IOException | GeneralSecurityException | RuntimeException e) {
            Safe.warn("SSL_CERT_FILE was not read, so HTTPS calls can fail: "
                    + e.getClass().getName());
            return null;
        }
    }

    /** The request with the Repro It headers of this thread. Outside an op it is unchanged. */
    public static HttpRequest tag(HttpRequest request) {
        Map<String, String> headers = Reproit.outboundHeaders(request.uri());
        if (headers.isEmpty()) {
            return request;
        }
        HttpRequest.Builder copy = HttpRequest.newBuilder(
                request, (name, value) -> !headers.containsKey(name.toLowerCase(
                        java.util.Locale.ROOT)));
        headers.forEach(copy::header);
        return copy.build();
    }
}
