# Verify a capture from a GitHub issue

A reporter attaches a capture file to an issue. A maintainer asks for a check. A GitHub Actions workflow replays the file in a container with no network and writes one comment. The comment shows the result on the default branch and, if you ask, on an older version.

## Setup

1. Set up reproit in your app: run `reproit init` and commit `.reproit/config.toml`. Do not commit `.reproit/local.key`.
2. Copy [`reproit-verify-issue.yml`](reproit-verify-issue.yml) to `.github/workflows/` on your default branch.
3. In the step `Build the images`, edit the lines between `app: begin` and `app: end`, and the `FROM` line. The example is for Node.js. The image must hold your app, its dependencies, and `.reproit/config.toml` in `/app`.
4. Set `REPROIT_VERSION` to a release that has `reproit export`. Version 0.4.8 does not have it.
5. Create the label `verify-cap`.

The workflow needs no secret. It works for public repositories. The automatic token cannot download attachments of a private repository.

## Reporter

1. Run `reproit export <id>` to make a portable `.cap` file.
2. Run `reproit show <file>` and read all of the output. Do not attach the file if it shows private data. An issue of a public repository is public.
3. Add `.txt` to the file name, for example `bug.cap.txt`. GitHub does not accept a `.cap` attachment.
4. Attach the file to the issue. Attach one capture file only. The limit is 5 MiB.

## Maintainer

- Add the label `verify-cap` to check the default branch. To check again, remove the label and add it.
- Or comment `/verify-cap` to check the default branch.
- Or comment `/verify-cap v1.2.3` to check that tag and the default branch. You can use a full commit SHA that a tag or the default branch contains.

The attachment can be in the issue or in your comment. A link in your comment has priority.

| Result | Meaning |
|---|---|
| `still_fails` | The recorded failure occurs. |
| `fixed` | The recorded failure does not occur. |
| `diverged` | The app made a call that the capture does not hold. |
| `error`, `timeout` | The replay did not give a result. Run `reproit <file>` on your machine. |
| `no_image` | The image of the old version did not build. |

## Security limits

**Your app code runs on input from a stranger.** A defect in the app, in a dependency, or in reproit can let the file run code.

- The replay container has no network, no Linux capabilities, no new privileges, and no root user. It has memory, CPU, process, and time limits. It gets no token and no secret.
- The container shares the kernel of the runner. A container is not a full security boundary. Use GitHub-hosted runners, which GitHub discards after the job. Do not use a self-hosted runner.
- The job that runs the app has a read-only token. A different job writes the comment.
- Code that runs in the container can give a false result. Treat each result as a hint, not as proof.
- The call list comes from the file of the reporter. The comment shows it as plain text.
- Only a user with triage or write access can start a check.
- The build step has network access. It runs your code and your dependencies, also those of the old version that you name. It does not get the file.
- Do not add secrets, caches, or a write permission to the `verify` job.
- The install script of reproit comes from the GitHub release that you pin, and it checks the SHA-256 sum of the program.
