# Deploying

Put `reproit proxy -- <app>` in front of your start command. Set `REPROIT_KEY` in the environment, and `REPROIT_API_KEY` for the Cloud sink. A backend URL that the proxy cannot use gives a warning on stderr. The app then uses that backend directly and still runs.

Most platforms erase the disk at each restart. Set `[sink] kind = "cloud"` or `"s3"` there, because the default sink is a local folder. The proxy uploads each capture at once. It keeps a failed upload in `[store] cache_dir` and tries again at the next start, if that folder is still there.

**Serverless:** only Cloudflare Workers and Vercel Edge work today ([sdks.md](sdks.md#cloudflare-workers-and-vercel-edge)). AWS Lambda and Vercel Node functions are not supported.

## Heroku

```text
web: reproit proxy -- node server.js
```

`DATABASE_URL` works as it is, also with `ssl` set in code. The proxy uses TLS when the server offers it. To refuse plaintext, set `[proxy] postgres_tls = "require"`.

## AWS RDS

```sh
DATABASE_URL="postgres://user:pass@db.abc.us-east-1.rds.amazonaws.com/app?sslmode=require"
```

`require` encrypts and does not check the certificate, as in libpq. To check it, use `sslmode=verify-full` and set `[proxy] upstream_ca` to the RDS `global-bundle.pem`.

## Neon

Use the URL from the Neon console, pooled or direct. The proxy keeps TLS to Neon and changes `sslmode` and `channel_binding` only in the URL that the app gets.

## MongoDB Atlas

```sh
MONGODB_URL="mongodb+srv://user:pass@cluster0.abc.mongodb.net/app"
```

The proxy reads the DNS records at start and connects to the primary. After a failover, restart `reproit proxy`, because writes fail until then. Load-balanced clusters (`loadBalanced=true`) are not recorded.

## Cloud Run and Cloud SQL

A Unix socket URL (`?host=/cloudsql/...`) is not recorded. Run the Cloud SQL Auth Proxy as a sidecar container on TCP, and set:

```sh
DATABASE_URL="postgres://user:pass@127.0.0.1:5432/app?sslmode=disable"
```

The Auth Proxy encrypts the connection. The Cloud SQL language connectors do not read a URL, so they are not recorded.

## Railway and Render

Use `reproit proxy -- <your start command>` as the start command, and a remote sink. On Railway, set `RAILWAY_DEPLOYMENT_DRAINING_SECONDS=25`, so that the last captures can upload.

## Kubernetes

```yaml
command: ["reproit", "proxy", "--", "node", "server.js"]
env: [{name: REPROIT_KEY, valueFrom: {secretKeyRef: {name: reproit, key: key}}}]
```

Wrap the app in its own container, not in a sidecar. Set `terminationGracePeriodSeconds` to 25 or more on the pod. With `readOnlyRootFilesystem`, mount an `emptyDir` and set `[store] cache_dir` to it. On Linux the app gets `SIGTERM` if `reproit` dies, so the container stops and Kubernetes restarts it.

## GitLab CI

```yaml
reproit:
  script:
    - curl -fsSL https://reproit.com/install.sh | sh
    - ~/.local/bin/reproit check --report
```

Set `REPROIT_KEY` and `REPROIT_API_KEY` as masked CI variables. The branch comes from the GitLab variables. Buildkite works in the same way.
