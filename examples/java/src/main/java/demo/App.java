package demo;

import com.reproit.Reproit;
import com.reproit.jdbc.ReproitDataSource;
import com.reproit.servlet.ReproitFilter;
import com.zaxxer.hikari.HikariConfig;
import com.zaxxer.hikari.HikariDataSource;
import jakarta.servlet.DispatcherType;
import java.util.Map;
import javax.sql.DataSource;
import org.springframework.boot.SpringApplication;
import org.springframework.boot.autoconfigure.SpringBootApplication;
import org.springframework.boot.web.servlet.FilterRegistrationBean;
import org.springframework.context.annotation.Bean;
import org.springframework.core.Ordered;
import org.springframework.http.ResponseEntity;
import org.springframework.jdbc.core.JdbcTemplate;
import org.springframework.web.bind.annotation.GetMapping;
import org.springframework.web.bind.annotation.PathVariable;
import org.springframework.web.bind.annotation.RestController;

@SpringBootApplication
@RestController
public class App {
    private final JdbcTemplate db;

    App(JdbcTemplate db) {
        this.db = db;
    }

    /** First in the chain, so that the whole request is one operation. */
    @Bean
    static FilterRegistrationBean<ReproitFilter> reproit() {
        FilterRegistrationBean<ReproitFilter> filter =
                new FilterRegistrationBean<>(new ReproitFilter());
        filter.setDispatcherTypes(DispatcherType.REQUEST, DispatcherType.ASYNC);
        filter.setOrder(Ordered.HIGHEST_PRECEDENCE);
        return filter;
    }

    /** The wrapper goes around the pool. */
    @Bean
    static DataSource dataSource() {
        HikariConfig config = new HikariConfig();
        config.setJdbcUrl(ReproitDataSource.jdbcUrl(System.getenv("DATABASE_URL")));
        // Both keep the driver from sending statements that no operation owns.
        config.setConnectionTestQuery("SHOW server_version");
        config.addDataSourceProperty("assumeMinServerVersion", "9.0");
        return new ReproitDataSource(new HikariDataSource(config));
    }

    @GetMapping("/orders/{id}")
    ResponseEntity<Map<String, Integer>> order(@PathVariable int id) {
        int total = db.queryForObject(
                "SELECT total_cents FROM orders WHERE id = ?", Integer.class, id);
        Reproit.assertCondition(total >= 0, "order total is negative");
        return ResponseEntity.ok(Map.of("id", id, "total", total));
    }

    public static void main(String[] args) {
        SpringApplication.run(App.class, args);
    }
}
