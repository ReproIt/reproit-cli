import com.reproit.Reproit;
import com.reproit.http.ReproitHttp;
import com.reproit.http.ReproitHttpClient;
import com.reproit.jdbc.ReproitDataSource;
import com.reproit.jedis.ReproitJedis;
import com.reproit.servlet.ReproitFilter;
import com.zaxxer.hikari.HikariConfig;
import com.zaxxer.hikari.HikariDataSource;
import jakarta.servlet.http.HttpServlet;
import jakarta.servlet.http.HttpServletRequest;
import jakarta.servlet.http.HttpServletResponse;
import java.io.IOException;
import java.net.URI;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse.BodyHandlers;
import java.nio.file.Files;
import java.sql.Connection;
import java.sql.PreparedStatement;
import java.sql.ResultSet;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import org.apache.catalina.Context;
import org.apache.catalina.startup.Tomcat;
import org.apache.tomcat.util.descriptor.web.FilterDef;
import org.apache.tomcat.util.descriptor.web.FilterMap;
import redis.clients.jedis.ConnectionPool;
import redis.clients.jedis.DefaultJedisClientConfig;
import redis.clients.jedis.HostAndPort;
import redis.clients.jedis.Jedis;

/** {@code GET /orders/<id>} and, with the argument {@code worker}, a job from a Redis list. */
public final class E2eApp {
    private static ReproitDataSource database;
    private static ConnectionPool redis;
    private static HttpClient http;
    private static final ExecutorService POOL = Executors.newFixedThreadPool(4, task -> {
        Thread thread = new Thread(task);
        thread.setDaemon(true);
        return thread;
    });

    public record Order(int id) {}

    private static String discount(int id) {
        try (var connection = redis.getResource()) {
            return new Jedis(connection).get("discount:" + id);
        }
    }

    private static String price(int id) throws Exception {
        String item;
        Integer price;
        try (Connection db = database.getConnection();
                PreparedStatement query = db.prepareStatement(
                        "SELECT item, price_cents FROM orders WHERE id = ?")) {
            query.setInt(1, id);
            try (ResultSet row = query.executeQuery()) {
                row.next();
                item = row.getString(1);
                price = row.getObject(2, Integer.class);
            }
        }
        String discount = CompletableFuture.supplyAsync(
                () -> discount(id), Reproit.executor(POOL)).get();
        HttpRequest rates = HttpRequest.newBuilder(
                URI.create(System.getenv("MOCK_URL") + "/rates")).build();
        String rate = http.send(rates, BodyHandlers.ofString()).body();
        int cents = price;
        return item + " " + cents + " " + discount + " " + rate + " " + Reproit.newUuid() + " "
                + Reproit.now();
    }

    private static final class Orders extends HttpServlet {
        private static final long serialVersionUID = 1L;

        @Override
        protected void doGet(HttpServletRequest request, HttpServletResponse response)
                throws IOException {
            try {
                int id = Integer.parseInt(request.getRequestURI().substring("/orders/".length()));
                response.getWriter().print(price(id));
            } catch (RuntimeException e) {
                throw e;
            } catch (Exception e) {
                throw new IllegalStateException(e);
            }
        }
    }

    private static HostAndPort redisServer() {
        URI url = URI.create(System.getenv("REDIS_URL"));
        return new HostAndPort(url.getHost(), url.getPort());
    }

    public static void main(String[] args) throws Exception {
        HikariConfig config = new HikariConfig();
        config.setJdbcUrl(ReproitDataSource.jdbcUrl(System.getenv("DATABASE_URL")));
        config.setMaximumPoolSize(4);
        config.setConnectionTestQuery("SHOW server_version");
        // Else the driver sends an untagged SET on each new connection, also while requests run.
        config.addDataSourceProperty("assumeMinServerVersion", "9.0");
        config.setInitializationFailTimeout(-1);
        database = new ReproitDataSource(new HikariDataSource(config));
        http = ReproitHttpClient.wrap(
                ReproitHttp.newBuilder().version(HttpClient.Version.HTTP_1_1).build());
        redis = new ConnectionPool(ReproitJedis.factory(redisServer(),
                DefaultJedisClientConfig.builder().build()));
        if (args.length > 0) {
            worker();
            return;
        }
        Tomcat tomcat = new Tomcat();
        tomcat.setBaseDir(Files.createTempDirectory("reproit-e2e-tomcat").toString());
        tomcat.setPort(Integer.parseInt(System.getenv("PORT")));
        tomcat.getConnector().setProperty("address", "127.0.0.1");
        Context context = tomcat.addContext("", null);
        Tomcat.addServlet(context, "orders", new Orders());
        context.addServletMappingDecoded("/orders/*", "orders");
        FilterDef filter = new FilterDef();
        filter.setFilterName("reproit");
        filter.setFilter(new ReproitFilter());
        context.addFilterDef(filter);
        FilterMap map = new FilterMap();
        map.setFilterName("reproit");
        map.addURLPatternDecoded("/*");
        context.addFilterMap(map);
        tomcat.start();
        tomcat.getServer().await();
    }

    private static void worker() throws Exception {
        var job = Reproit.job("price-order", Order.class,
                (Order order, Map<String, String> metadata) -> price(order.id()));
        job.replay();
        try (Jedis queue = new Jedis(redisServer())) {
            List<String> message = queue.blpop(30, "jobs");
            job.run(new Order(Integer.parseInt(message.get(1))), Map.of("queue", "jobs"));
        }
    }
}
