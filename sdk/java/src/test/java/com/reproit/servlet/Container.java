package com.reproit.servlet;

import io.undertow.Undertow;
import io.undertow.servlet.Servlets;
import io.undertow.servlet.api.DeploymentInfo;
import io.undertow.servlet.api.DeploymentManager;
import jakarta.servlet.DispatcherType;
import jakarta.servlet.Filter;
import jakarta.servlet.Servlet;
import java.net.InetSocketAddress;
import java.nio.file.Files;
import java.util.EnumSet;
import org.apache.catalina.Context;
import org.apache.catalina.Wrapper;
import org.apache.catalina.startup.Tomcat;
import org.apache.tomcat.util.descriptor.web.FilterDef;
import org.apache.tomcat.util.descriptor.web.FilterMap;
import org.eclipse.jetty.ee10.servlet.FilterHolder;
import org.eclipse.jetty.ee10.servlet.ServletContextHandler;
import org.eclipse.jetty.ee10.servlet.ServletHolder;
import org.eclipse.jetty.server.Server;
import org.eclipse.jetty.server.ServerConnector;

/** One real servlet container with the filter in front of one servlet. */
enum Container {
    TOMCAT, JETTY, UNDERTOW;

    record Running(int port, AutoCloseable stop) implements AutoCloseable {
        @Override
        public void close() throws Exception {
            stop.close();
        }
    }

    Running start(Servlet servlet) throws Exception {
        return switch (this) {
            case TOMCAT -> tomcat(servlet);
            case JETTY -> jetty(servlet);
            case UNDERTOW -> undertow(servlet);
        };
    }

    // The newest Tomcat deprecates these two methods, and the oldest one tested has no others.
    @SuppressWarnings("deprecation")
    private static Running tomcat(Servlet servlet) throws Exception {
        Tomcat tomcat = new Tomcat();
        tomcat.setBaseDir(Files.createTempDirectory("reproit-tomcat").toString());
        tomcat.setPort(0);
        tomcat.getConnector().setProperty("address", "127.0.0.1");
        Context context = tomcat.addContext("", null);
        Wrapper wrapper = Tomcat.addServlet(context, "test", servlet);
        wrapper.setAsyncSupported(true);
        wrapper.setMultipartConfigElement(new jakarta.servlet.MultipartConfigElement(""));
        context.addServletMappingDecoded("/", "test");
        FilterDef filter = new FilterDef();
        filter.setFilterName("reproit");
        filter.setFilter(new ReproitFilter());
        filter.setAsyncSupported("true");
        context.addFilterDef(filter);
        FilterMap map = new FilterMap();
        map.setFilterName("reproit");
        map.addURLPatternDecoded("/*");
        map.setDispatcher("REQUEST");
        map.setDispatcher("ASYNC");
        context.addFilterMap(map);
        tomcat.start();
        return new Running(tomcat.getConnector().getLocalPort(), () -> {
            tomcat.stop();
            tomcat.destroy();
        });
    }

    private static Running jetty(Servlet servlet) throws Exception {
        Server server = new Server(new InetSocketAddress("127.0.0.1", 0));
        ServletContextHandler context = new ServletContextHandler("/");
        ServletHolder holder = new ServletHolder(servlet);
        holder.setAsyncSupported(true);
        holder.getRegistration()
                .setMultipartConfig(new jakarta.servlet.MultipartConfigElement(""));
        context.addServlet(holder, "/");
        FilterHolder filter = new FilterHolder(new ReproitFilter());
        filter.setAsyncSupported(true);
        context.addFilter(filter, "/*",
                EnumSet.of(DispatcherType.REQUEST, DispatcherType.ASYNC));
        server.setHandler(context);
        server.start();
        int port = ((ServerConnector) server.getConnectors()[0]).getLocalPort();
        return new Running(port, server::stop);
    }

    private static Running undertow(Servlet servlet) throws Exception {
        Filter filter = new ReproitFilter();
        DeploymentInfo deployment = Servlets.deployment()
                .setClassLoader(Container.class.getClassLoader())
                .setContextPath("/")
                .setDeploymentName("test")
                .addServlet(Servlets.servlet("test", servlet.getClass(),
                                () -> new io.undertow.servlet.api.InstanceHandle<>() {
                                    @Override
                                    public Servlet getInstance() {
                                        return servlet;
                                    }

                                    @Override
                                    public void release() {
                                        // One instance for the whole test.
                                    }
                                })
                        .addMapping("/")
                        .setAsyncSupported(true)
                        .setMultipartConfig(new jakarta.servlet.MultipartConfigElement("")))
                .addFilter(Servlets.filter("reproit", ReproitFilter.class,
                                () -> new io.undertow.servlet.api.InstanceHandle<>() {
                                    @Override
                                    public Filter getInstance() {
                                        return filter;
                                    }

                                    @Override
                                    public void release() {
                                        // One instance for the whole test.
                                    }
                                })
                        .setAsyncSupported(true))
                .addFilterUrlMapping("reproit", "/*", DispatcherType.REQUEST)
                .addFilterUrlMapping("reproit", "/*", DispatcherType.ASYNC);
        DeploymentManager manager = Servlets.defaultContainer().addDeployment(deployment);
        manager.deploy();
        Undertow server = Undertow.builder()
                .addHttpListener(0, "127.0.0.1")
                // Newer releases take 2 MiB by default, and a test sends more.
                .setServerOption(io.undertow.UndertowOptions.MAX_ENTITY_SIZE, 16L << 20)
                .setHandler(manager.start())
                .build();
        server.start();
        int port = ((InetSocketAddress) server.getListenerInfo().get(0).getAddress()).getPort();
        return new Running(port, () -> {
            server.stop();
            manager.stop();
            manager.undeploy();
        });
    }
}
