# Deploying

```bash
reproit proxy -- node server.js
```

Put `reproit proxy --` before your start command. It passes `SIGTERM` and `SIGINT` to the app and exits with the status of the app.

| Go to | |
|---|---|
| [Before you deploy](#before-you-deploy) | Files, keys, and the sink |
| [Docker](#docker), [Docker Compose](#docker-compose), [Kubernetes](#kubernetes) | Containers |
| [Heroku](#heroku), [Render](#render), [Railway](#railway), [Cloud Run](#cloud-run-and-cloud-sql) | Platforms |
| [Managed databases](#managed-databases) | RDS, Neon, Supabase, PlanetScale, MongoDB Atlas |
| [Serverless](#serverless) | AWS Lambda, Vercel, Cloudflare Workers |
| [GitHub Actions](#github-actions), [GitLab CI](#gitlab-ci) | CI |

## Before you deploy

```bash
reproit init --cloud -- node server.js
git add .reproit        # .reproit/.gitignore leaves the keys and the captures out
cat .reproit/local.key  # the value of REPROIT_KEY. Put it in your secret store.
```

`--cloud` sends the captures to Repro It Cloud. Use it, or `[sink] kind = "s3"`, on a platform that erases the disk, because the default sink is a local folder.

| Secret | Value | Needed by |
|---|---|---|
| `REPROIT_KEY` | The 64 hex digits in `.reproit/local.key` | Production and CI |
| `REPROIT_API_KEY` | A Cloud key with the `ingest` scope | Production, with the Cloud sink |
| `REPROIT_API_KEY` | A Cloud key with the `ci` scope | CI, with the Cloud sink |

Create the Cloud keys in Settings. Each scope is in [API key scopes](cloud-and-notifications.md#api-key-scopes).

- `reproit proxy` stops with exit code 2 if a key that it needs is missing. Set the secrets before the first deploy.
- If the proxy cannot use a backend URL, it prints a warning. The app then uses that backend directly.
- A failed Cloud upload stays in `[store] cache_dir`. The next start sends it, if that folder still exists.

## Docker

**Alpine**

```dockerfile
FROM node:24-alpine
RUN apk add --no-cache curl
RUN curl -fsSL https://reproit.com/install.sh | REPROIT_INSTALL_DIR=/usr/local/bin sh
WORKDIR /app
COPY package*.json ./
RUN npm ci
COPY --chown=node:node . .
USER node
ENTRYPOINT ["reproit", "proxy", "--", "node", "server.js"]
```

**Debian**

```dockerfile
FROM node:24-bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends curl ca-certificates \
  && rm -rf /var/lib/apt/lists/*
RUN curl -fsSL https://reproit.com/install.sh | REPROIT_INSTALL_DIR=/usr/local/bin sh
WORKDIR /app
COPY package*.json ./
RUN npm ci
COPY --chown=node:node . .
USER node
ENTRYPOINT ["reproit", "proxy", "--", "node", "server.js"]
```

**`.dockerignore`**

```text
node_modules
.reproit/local.key
.reproit/ca.key
.reproit/captures
.reproit/cache
```

The Linux binary is static, so one build runs on Alpine and Debian. Use the exec form of `ENTRYPOINT`, because the shell form does not pass signals.

- Keep `ca-certificates` in a `-slim` image. Without it, Cloud and S3 sinks and notices fail with `No CA certificates were loaded from the system`.
- Keep `.dockerignore`. Without it, `COPY . .` puts your private keys in the image.
- The image must hold `.reproit/config.toml`, and the user of the app must be able to write to `.reproit/`.
- To pin a release, set `REPROIT_VERSION=v0.4.6` next to `REPROIT_INSTALL_DIR`.

## Docker Compose

```yaml
services:
  app:
    build: .
    ports: ["3000:3000"]
    environment:
      DATABASE_URL: postgres://postgres:secret@db:5432/postgres
      REPROIT_KEY: ${REPROIT_KEY:?}
      REPROIT_API_KEY: ${REPROIT_API_KEY:?}
    stop_grace_period: 25s
    depends_on:
      db: { condition: service_healthy }
  db:
    image: postgres:17
    environment: { POSTGRES_PASSWORD: secret }
    healthcheck:
      test: ["CMD-SHELL", "pg_isready -U postgres"]
      interval: 2s
```

The grace period gives the last captures time to upload.

## Kubernetes

```bash
kubectl create secret generic reproit \
  --from-literal=key="$(cat .reproit/local.key)" \
  --from-literal=api-key="$REPROIT_API_KEY"
```

```yaml
apiVersion: apps/v1
kind: Deployment
metadata:
  name: shop
spec:
  selector: { matchLabels: { app: shop } }
  template:
    metadata: { labels: { app: shop } }
    spec:
      terminationGracePeriodSeconds: 25
      containers:
        - name: shop
          image: registry.example.com/shop:latest
          command: ["reproit", "proxy", "--", "node", "server.js"]
          env:
            - name: REPROIT_KEY
              valueFrom: { secretKeyRef: { name: reproit, key: key } }
            - name: REPROIT_API_KEY
              valueFrom: { secretKeyRef: { name: reproit, key: api-key } }
```

Run `reproit proxy` in the container of the app, not in a sidecar. If `reproit` dies, the app gets `SIGTERM`, so the container stops and Kubernetes restarts it.

For `readOnlyRootFilesystem: true`, mount an `emptyDir` at a path that the app user can write to. Then set that path in `.reproit/config.toml`:

```toml
[store]
cache_dir = "/var/cache/reproit"
```

## Heroku

Install the binary in the build. For Node.js, in `package.json`:

```json
{
  "scripts": {
    "heroku-postbuild": "curl -fsSL https://reproit.com/install.sh | REPROIT_INSTALL_DIR=$PWD/bin sh"
  }
}
```

Start the app through it, in `Procfile`:

```text
web: bin/reproit proxy -- node server.js
```

Set the secrets:

```bash
heroku config:set REPROIT_KEY="$(cat .reproit/local.key)" REPROIT_API_KEY="reproit_live_..."
```

- Heroku runs `heroku-postbuild` in place of `build`. If your app has a build step, put `npm run build &&` before the command.
- `DATABASE_URL` needs no change, also when the code sets `ssl`. The proxy uses TLS when the server offers it, and does not check the certificate.
- To refuse plaintext, set `[proxy] postgres_tls = "require"`. To check the certificate too, see [Postgres TLS](config.md#postgres-tls).

## Render

| Setting | Value |
|---|---|
| Build command | `npm ci && curl -fsSL https://reproit.com/install.sh \| REPROIT_INSTALL_DIR=$PWD/bin sh` |
| Start command | `bin/reproit proxy -- node server.js` |
| Environment | `REPROIT_KEY`, `REPROIT_API_KEY` (`ingest` scope) |

Use a remote sink, because the disk does not survive a deploy.

## Railway

Deploy the [Dockerfile](#docker) above and set these variables on the service:

```bash
REPROIT_KEY=<the 64 hex digits in .reproit/local.key>
REPROIT_API_KEY=<a Cloud key with the ingest scope>
RAILWAY_DEPLOYMENT_DRAINING_SECONDS=25
```

The draining time lets the last captures upload before Railway stops the container.

## Cloud Run and Cloud SQL

```bash
DATABASE_URL="postgres://user:pass@127.0.0.1:5432/app?sslmode=disable"
```

Run the Cloud SQL Auth Proxy as a sidecar container on TCP port 5432. It encrypts the connection to Cloud SQL.

- The proxy does not record a Unix socket URL (`?host=/cloudsql/...`).
- The Cloud SQL language connectors do not read a URL, so the proxy does not record them.

## Managed databases

| Provider | URL |
|---|---|
| AWS RDS | `DATABASE_URL="postgres://user:pass@db.abc.us-east-1.rds.amazonaws.com/app?sslmode=require"` |
| Neon | `DATABASE_URL="postgresql://user:pass@ep-abc.us-east-2.aws.neon.tech/app?sslmode=require&channel_binding=require"` |
| Supabase | `DATABASE_URL="postgresql://postgres:pass@db.abc.supabase.co:5432/postgres?sslmode=require"` |
| PlanetScale | `MYSQL_URL="mysql://user:pass@aws.connect.psdb.cloud/app?sslaccept=strict"` |
| MongoDB Atlas | `MONGODB_URL="mongodb+srv://user:pass@cluster0.abc.mongodb.net/app"` |

Copy the URL from the console of the provider. The proxy opens TLS to the server and gives the app a local URL.

**Check the certificate.** For Postgres, `sslmode=require` encrypts and does not check the certificate, as in libpq. For RDS, download the CA bundle and use `sslmode=verify-full`:

```bash
curl -fsSL -o rds-ca.pem https://truststore.pki.rds.amazonaws.com/global/global-bundle.pem
```

```toml
[proxy]
upstream_ca = "rds-ca.pem"
```

- **Neon:** pooled and direct URLs work. The proxy changes `sslmode` and `channel_binding` only in the URL that the app gets.
- **PlanetScale:** the URL must ask for TLS with `sslaccept`, `sslmode`, `ssl-mode`, or `ssl`. Without one, the proxy connects in plaintext.
- **MongoDB Atlas:** the proxy finds the primary at start. After a failover, restart `reproit proxy`, because writes fail until then. The proxy does not record a load-balanced cluster (`loadBalanced=true`).
- **Another variable name:** set it in [`[env]`](config.md#env), for example `mysql = "DATABASE_URL"` and `database = "POSTGRES_URL"`.

## Serverless

A function cannot run the proxy, so the SDK records in process.

| Platform | Setup |
|---|---|
| AWS Lambda (`nodejs24.x`, or Python 3.12 and later) | [`withLambda` or `reproit.wrap_lambda`](sdks.md#aws-lambda-and-vercel-functions) |
| Vercel Functions (Node.js 24) | [`withVercel`](sdks.md#aws-lambda-and-vercel-functions) |
| Cloudflare Workers, Vercel Edge | [`withEdgeReproit`](sdks.md#cloudflare-workers-and-vercel-edge) |

1. Wrap the handler with the function in the table.
2. Set `REPROIT_KEY` and `REPROIT_API_KEY` (`ingest` scope) as secrets of the function.
3. Allow outbound HTTPS to Repro It Cloud. A Lambda function in a private subnet needs a NAT gateway.

Do not set `REPROIT_CONTROL`, and do not add a layer or an extension. Without a valid key, the handler runs unchanged. The upload times and the limits are in [Serverless limits](sdks.md#serverless-limits).

## GitHub Actions

Commit `.reproit/checks/`. Then add this workflow:

```yaml
name: reproit check
on:
  pull_request:
  push:
    branches: [main]

jobs:
  check:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - uses: actions/setup-node@v4
        with:
          node-version: 24
      - run: npm ci
      - name: Install reproit
        run: |
          curl -fsSL https://reproit.com/install.sh | sh
          echo "$HOME/.local/bin" >> "$GITHUB_PATH"
      - name: Replay the kept checks
        env:
          REPROIT_KEY: ${{ secrets.REPROIT_KEY }}
          REPROIT_API_KEY: ${{ secrets.REPROIT_API_KEY }}   # ci scope, only for the Cloud sink
        run: reproit check --markdown >> "$GITHUB_STEP_SUMMARY"
```

Replay is offline, so the job needs no database service. With the Cloud sink, `reproit check` also reports the results.

**Replay production traffic on a pull request.** This job needs the Cloud sink and [sampled success captures](verification.md#rolling-production-baseline-in-ci):

```yaml
jobs:
  baseline:
    if: github.event_name == 'pull_request'
    runs-on: ubuntu-latest
    steps:
      # checkout, app runtime, and the reproit install, as above
      - name: Replay the production baseline
        env:
          REPROIT_KEY: ${{ secrets.REPROIT_KEY }}
          REPROIT_API_KEY: ${{ secrets.REPROIT_API_KEY }}   # ci scope
        run: reproit check --from-cloud --limit 50 --jobs 4 --markdown >> "$GITHUB_STEP_SUMMARY"
```

**Protect the checks.** In `.github/CODEOWNERS`, ask for a review of each change to a kept check:

```text
/.reproit/checks/ @your-org/backend
```

- GitHub does not give secrets to a pull request from a fork, so the job fails there.
- Templates: [one service](ci-github-actions.yml) and [several repositories](ci-fusion-github-actions.yml).

## GitLab CI

```yaml
reproit:
  image: node:24
  script:
    - npm ci
    - curl -fsSL https://reproit.com/install.sh | sh
    - ~/.local/bin/reproit check --report
```

Set `REPROIT_KEY` and `REPROIT_API_KEY` (`ci` scope) as masked CI variables. `--report` sends the results to Repro It Cloud with any sink. The branch comes from the GitLab variables. Buildkite works in the same way.
