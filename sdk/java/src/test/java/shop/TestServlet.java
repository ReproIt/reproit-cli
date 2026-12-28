package shop;

import com.reproit.Reproit;
import jakarta.servlet.AsyncContext;
import jakarta.servlet.DispatcherType;
import jakarta.servlet.ReadListener;
import jakarta.servlet.ServletException;
import jakarta.servlet.ServletInputStream;
import jakarta.servlet.ServletOutputStream;
import jakarta.servlet.WriteListener;
import jakarta.servlet.http.HttpServlet;
import jakarta.servlet.http.HttpServletRequest;
import jakarta.servlet.http.HttpServletResponse;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.PrintWriter;
import java.nio.charset.StandardCharsets;
import java.util.Arrays;
import java.util.stream.Collectors;

public final class TestServlet extends HttpServlet {
    private static final long serialVersionUID = 1L;

    public static final RuntimeException BUG = new IllegalStateException("bug");

    @Override
    protected void service(HttpServletRequest request, HttpServletResponse response)
            throws ServletException, IOException {
        switch (request.getRequestURI()) {
            case "/echo" -> response.getOutputStream()
                    .write(request.getInputStream().readAllBytes());
            case "/reader" -> {
                response.setContentType("text/plain;charset=utf-8");
                response.getWriter().print(request.getReader().lines()
                        .collect(Collectors.joining("\n")));
            }
            case "/form" -> {
                response.setContentType("text/plain;charset=utf-8");
                response.getWriter().print(String.join(",",
                    request.getParameter("a"),
                    String.valueOf(request.getParameter("q")),
                    Arrays.toString(request.getParameterValues("b")),
                    String.valueOf(request.getParameterMap().size()),
                    String.valueOf(Arrays.asList(request.getParameterNames().nextElement()))));
            }
            case "/ignore" -> response.getWriter().print("ignored");
            case "/reject" -> response.sendError(401);
            case "/reject-status" -> {
                response.setStatus(401);
                response.getWriter().print("no");
            }
            case "/multipart" -> response.getWriter().print(new String(
                    request.getPart("f").getInputStream().readAllBytes(),
                    StandardCharsets.UTF_8));
            case "/boom" -> throw BUG;
            case "/error" -> response.sendError(503);
            case "/status" -> {
                response.setStatus(500);
                response.setHeader("X-Kind", "soft");
                response.getWriter().println("broken");
            }
            case "/writer" -> {
                response.setContentType("text/plain;charset=utf-8");
                PrintWriter out = response.getWriter();
                out.println("caf\u00e9");
                out.flush();
                out.printf("%d %s", 7, Reproit.currentOp() != null);
                out.write(" \ud83d".toCharArray());
                out.write("\ude00");
            }
            case "/op" -> response.getWriter().print(String.valueOf(Reproit.currentOp()));
            case "/big-response" -> response.getOutputStream()
                    .write(new byte[5 * 1024 * 1024]);
            case "/async" -> async(request);
            case "/dispatch" -> dispatch(request, response);
            case "/async-io" -> asyncIo(request, response);
            case "/forever" -> {
                ServletOutputStream out = response.getOutputStream();
                for (int i = 0; i < 10_000; i++) {
                    out.write(new byte[8192]);
                    out.flush();
                }
            }
            default -> response.setStatus(404);
        }
    }

    private static void async(HttpServletRequest request) {
        AsyncContext async = request.startAsync();
        async.start(() -> {
            try {
                Thread.sleep(50);
                HttpServletResponse out = (HttpServletResponse) async.getResponse();
                out.getWriter().print(Reproit.currentOp() + " "
                        + Reproit.recordValue("v", Integer.class, () -> 1));
            } catch (IOException | InterruptedException e) {
                throw new IllegalStateException(e);
            }
            async.complete();
        });
    }

    private static void dispatch(HttpServletRequest request, HttpServletResponse response)
            throws IOException {
        if (request.getDispatcherType() == DispatcherType.ASYNC) {
            response.getWriter().print(Reproit.currentOp() + " "
                    + new String(request.getInputStream().readAllBytes(),
                            StandardCharsets.UTF_8));
            if ("boom".equals(request.getQueryString())) {
                throw BUG;
            }
            return;
        }
        AsyncContext async = request.startAsync();
        new Thread(async::dispatch).start();
    }

    private static void asyncIo(HttpServletRequest request, HttpServletResponse response)
            throws IOException {
        AsyncContext async = request.startAsync();
        ServletInputStream in = request.getInputStream();
        ByteArrayOutputStream body = new ByteArrayOutputStream();
        in.setReadListener(new ReadListener() {
            @Override
            public void onDataAvailable() throws IOException {
                byte[] chunk = new byte[1024];
                while (in.isReady() && !in.isFinished()) {
                    int read = in.read(chunk);
                    if (read < 0) {
                        return;
                    }
                    body.write(chunk, 0, read);
                }
            }

            @Override
            public void onAllDataRead() throws IOException {
                ServletOutputStream out = response.getOutputStream();
                out.setWriteListener(new WriteListener() {
                    private boolean done;

                    @Override
                    public void onWritePossible() throws IOException {
                        if (!done && out.isReady()) {
                            done = true;
                            out.write(body.toByteArray());
                            async.complete();
                        }
                    }

                    @Override
                    public void onError(Throwable t) {
                        async.complete();
                    }
                });
            }

            @Override
            public void onError(Throwable t) {
                async.complete();
            }
        });
    }
}
