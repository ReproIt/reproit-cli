package shop;

import com.reproit.servlet.ReproitFilter;
import java.util.concurrent.CompletableFuture;
import org.springframework.boot.autoconfigure.SpringBootApplication;
import org.springframework.boot.web.servlet.FilterRegistrationBean;
import org.springframework.context.annotation.Bean;
import org.springframework.http.HttpStatus;
import org.springframework.http.ResponseEntity;
import org.springframework.web.bind.annotation.ExceptionHandler;
import org.springframework.web.bind.annotation.GetMapping;
import org.springframework.web.bind.annotation.PostMapping;
import org.springframework.web.bind.annotation.RequestBody;
import org.springframework.web.bind.annotation.RestController;
import jakarta.servlet.DispatcherType;
import jakarta.servlet.http.HttpServletRequest;
import com.reproit.Reproit;

@SpringBootApplication(proxyBeanMethods = false)
public class SpringApp {
    public record Order(int id, int total) {}

    @Bean
    FilterRegistrationBean<ReproitFilter> reproit() {
        FilterRegistrationBean<ReproitFilter> bean =
                new FilterRegistrationBean<>(new ReproitFilter());
        bean.setDispatcherTypes(DispatcherType.REQUEST, DispatcherType.ASYNC);
        bean.setOrder(Integer.MIN_VALUE);
        return bean;
    }

    @RestController
    public static class Orders {
        @PostMapping("/orders")
        Order create(@RequestBody Order order) {
            return order;
        }

        @GetMapping("/broken")
        String broken() {
            throw new IllegalStateException("no price");
        }

        @GetMapping("/handled")
        String handled() {
            throw new UnsupportedOperationException("handled");
        }

        @GetMapping("/later")
        CompletableFuture<String> later() {
            return CompletableFuture.supplyAsync(Reproit.wrapSupplier(Reproit::currentOp));
        }

        @ExceptionHandler(UnsupportedOperationException.class)
        ResponseEntity<String> own(UnsupportedOperationException e, HttpServletRequest request) {
            request.setAttribute(ReproitFilter.ERROR_ATTRIBUTE, e);
            return ResponseEntity.status(HttpStatus.INTERNAL_SERVER_ERROR).body("own");
        }
    }
}
