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
import org.eclipse.jetty.util.thread.QueuedThreadPool;

/** One real servlet container with the filter in front of one servlet. */
enum Container {
    TOMCAT, JETTY, UNDERTOW;

    record Running(int port, AutoCloseable stop) implements AutoCloseable {
        @Override
        public void close() throws Exception {
            stop.close();
        }
    }

    /**
     * @param workers the request threads of the server, or 0 for its own number
     * @param filtered whether the filter of the SDK is in front of the servlet
     */
    record Setup(int workers, boolean filtered) {
        static final Setup USUAL = new Setup(0, true);
    }

    Running start(Servlet servlet) throws Exception {
        return start(servlet, Setup.USUAL);
    }

    Running start(Servlet servlet, Setup setup) throws Exception {
        return switch (this) {
            case TOMCAT -> tomcat(servlet, setup);
            case JETTY -> jetty(servlet, setup);
            case UNDERTOW -> undertow(servlet, setup);
        };
    }

    // The newest Tomcat deprecates these two methods, and the oldest one tested has no others.
    @SuppressWarnings("deprecation")
    private static Running tomcat(Servlet servlet, Setup setup) throws Exception {
        Tomcat tomcat = new Tomcat();
        tomcat.setBaseDir(Files.createTempDirectory("reproit-tomcat").toString());
        tomcat.setPort(0);
        tomcat.getConnector().setProperty("address", "127.0.0.1");
        if (setup.workers() > 0) {
            tomcat.getConnector().setProperty("maxThreads", "" + setup.workers());
            tomcat.getConnector().setProperty("minSpareThreads", "" + setup.workers());
        }
        Context context = tomcat.addContext("", null);
        Wrapper wrapper = Tomcat.addServlet(context, "test", servlet);
        wrapper.setAsyncSupported(true);
        wrapper.setMultipartConfigElement(new jakarta.servlet.MultipartConfigElement(""));
        context.addServletMappingDecoded("/", "test");
        FilterDef filter = new FilterDef();
        filter.setFilterName("reproit");
        filter.setFilter(new ReproitFilter());
        filter.setAsyncSupported("true");
        FilterMap map = new FilterMap();
        map.setFilterName("reproit");
        map.addURLPatternDecoded("/*");
        map.setDispatcher("REQUEST");
        map.setDispatcher("ASYNC");
        if (setup.filtered()) {
            context.addFilterDef(filter);
            context.addFilterMap(map);
        }
        tomcat.start();
        return new Running(tomcat.getConnector().getLocalPort(), () -> {
            tomcat.stop();
            tomcat.destroy();
        });
    }

    private static Running jetty(Servlet servlet, Setup setup) throws Exception {
        // Jetty also takes its acceptor and selector from the pool, so they come on top.
        Server server = setup.workers() == 0 ? new Server()
                : new Server(new QueuedThreadPool(setup.workers() + 2));
        ServerConnector connector = setup.workers() == 0 ? new ServerConnector(server)
                : new ServerConnector(server, 1, 1);
        connector.setHost("127.0.0.1");
        server.addConnector(connector);
        ServletContextHandler context = new ServletContextHandler("/");
        ServletHolder holder = new ServletHolder(servlet);
        holder.setAsyncSupported(true);
        holder.getRegistration()
                .setMultipartConfig(new jakarta.servlet.MultipartConfigElement(""));
        context.addServlet(holder, "/");
        FilterHolder filter = new FilterHolder(new ReproitFilter());
        filter.setAsyncSupported(true);
        if (setup.filtered()) {
            context.addFilter(filter, "/*",
                    EnumSet.of(DispatcherType.REQUEST, DispatcherType.ASYNC));
        }
        server.setHandler(context);
        server.start();
        int port = connector.getLocalPort();
        return new Running(port, server::stop);
    }

    private static Running undertow(Servlet servlet, Setup setup) throws Exception {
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
                        .setMultipartConfig(new jakarta.servlet.MultipartConfigElement("")));
        if (setup.filtered()) {
            deployment.addFilter(Servlets.filter("reproit", ReproitFilter.class,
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
        }
        DeploymentManager manager = Servlets.defaultContainer().addDeployment(deployment);
        manager.deploy();
        Undertow.Builder builder = Undertow.builder()
                .addHttpListener(0, "127.0.0.1")
                // Newer releases take 2 MiB by default, and a test sends more.
                .setServerOption(io.undertow.UndertowOptions.MAX_ENTITY_SIZE, 16L << 20)
                .setHandler(manager.start());
        if (setup.workers() > 0) {
            builder.setIoThreads(2).setWorkerThreads(setup.workers());
        }
        Undertow server = builder.build();
        server.start();
        int port = ((InetSocketAddress) server.getListenerInfo().get(0).getAddress()).getPort();
        return new Running(port, () -> {
            server.stop();
            manager.stop();
            manager.undeploy();
        });
    }
}
