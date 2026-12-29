package com.reproit.http;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertThrows;

import com.reproit.FakeEngine;
import com.reproit.internal.Control;
import com.sun.net.httpserver.HttpsConfigurator;
import com.sun.net.httpserver.HttpsServer;
import java.io.IOException;
import java.io.InputStream;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.URI;
import java.nio.file.Files;
import java.nio.file.Path;
import java.security.KeyStore;
import java.util.ArrayList;
import java.util.List;
import javax.net.ssl.HttpsURLConnection;
import javax.net.ssl.KeyManagerFactory;
import javax.net.ssl.SSLContext;
import javax.net.ssl.SSLHandshakeException;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;

/** A client that is not {@code java.net.http}, such as OkHttp, can trust the CA of the proxy. */
@Timeout(60)
class TrustTest {
    private static final String PASSWORD = "changeit";

    @TempDir
    Path dir;

    private void keytool(String... args) throws Exception {
        List<String> command = new ArrayList<>(List.of(
                Path.of(System.getProperty("java.home"), "bin", "keytool").toString()));
        command.addAll(List.of(args));
        command.addAll(List.of("-alias", "test", "-storepass", PASSWORD, "-keystore",
                dir.resolve("keys.p12").toString()));
        Process process = new ProcessBuilder(command).redirectErrorStream(true).start();
        String out = new String(process.getInputStream().readAllBytes());
        assertEquals(0, process.waitFor(), out);
    }

    private HttpsServer server() throws Exception {
        keytool("-genkeypair", "-keyalg", "EC", "-dname", "CN=localhost", "-ext",
                "SAN=dns:localhost,ip:127.0.0.1", "-storetype", "PKCS12");
        keytool("-exportcert", "-rfc", "-file", dir.resolve("ca.pem").toString());
        KeyStore store = KeyStore.getInstance("PKCS12");
        try (InputStream in = Files.newInputStream(dir.resolve("keys.p12"))) {
            store.load(in, PASSWORD.toCharArray());
        }
        KeyManagerFactory keys =
                KeyManagerFactory.getInstance(KeyManagerFactory.getDefaultAlgorithm());
        keys.init(store, PASSWORD.toCharArray());
        SSLContext context = SSLContext.getInstance("TLS");
        context.init(keys.getKeyManagers(), null, null);
        HttpsServer server = HttpsServer.create(
                new InetSocketAddress(InetAddress.getLoopbackAddress(), 0), 0);
        server.setHttpsConfigurator(new HttpsConfigurator(context));
        server.createContext("/", exchange -> {
            exchange.sendResponseHeaders(204, -1);
            exchange.close();
        });
        server.start();
        return server;
    }

    private static int status(HttpsServer server, SSLContext trust) throws IOException {
        URI uri = URI.create("https://127.0.0.1:" + server.getAddress().getPort() + "/");
        HttpsURLConnection connection = (HttpsURLConnection) uri.toURL().openConnection();
        if (trust != null) {
            connection.setSSLSocketFactory(trust.getSocketFactory());
        }
        return connection.getResponseCode();
    }

    @Test
    void anotherClientTrustsTheCaOfTheProxy() throws Exception {
        HttpsServer server = server();
        try (FakeEngine engine = new FakeEngine()) {
            assertThrows(SSLHandshakeException.class, () -> status(server, null));
            engine.environment.put("SSL_CERT_FILE", dir.resolve("ca.pem").toString());
            assertEquals(204, status(server, ReproitHttp.sslContext()));
            assertEquals(1, ReproitHttp.trustManager().getAcceptedIssuers().length);
            // A file that cannot be read warns, and the client keeps its own trust.
            engine.environment.put("SSL_CERT_FILE", dir.resolve("none.pem").toString());
            assertNull(ReproitHttp.trustManager());
            assertNull(ReproitHttp.sslContext());
        } finally {
            server.stop(0);
        }
    }

    @Test
    void withoutReproitTheClientKeepsItsOwnTrust() {
        Control previous = Control.get();
        Control.set(Control.fromEnvironment(
                name -> name.equals("SSL_CERT_FILE") ? "/etc/ssl/cert.pem" : null));
        try {
            assertNull(ReproitHttp.trustManager());
            assertNull(ReproitHttp.sslContext());
        } finally {
            Control.set(previous);
        }
    }
}
