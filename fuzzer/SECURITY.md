# Security

Only run a campaign against infrastructure that you own or have permission to test.

Use a test target unless an authorized production campaign requires production access.
Keep the campaign grant in task-owned local state.
Do not add the grant to source control, command arguments, logs, or campaign files.

Stop the campaign if an adapter selects a target outside its allowlist.
Stop the campaign if cleanup fails.
Inspect the target before you start another case.

Report a security issue through the private Repro It security contact.
Do not include credentials, customer data, request bodies, campaign grants, or
production output in the report.
