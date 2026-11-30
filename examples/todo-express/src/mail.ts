// Mail goes out through Mailpit's HTTP API. Only this module knows the wire
// format, so the SDK conversion can replace it in one place.

const SEND_TIMEOUT_MS = 5000;
const SENDER = "todo@example.test";

let baseUrl: string | undefined;

export function connectMail(url: string): void {
  baseUrl = url.replace(/\/+$/, "");
}

export async function sendMail(to: string, subject: string, text: string): Promise<void> {
  if (!baseUrl) throw new Error("mail not connected");
  const res = await fetch(`${baseUrl}/api/v1/send`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({
      From: { Email: SENDER },
      To: [{ Email: to }],
      Subject: subject,
      Text: text,
    }),
    signal: AbortSignal.timeout(SEND_TIMEOUT_MS),
  });
  if (!res.ok) throw new Error(`mail send failed with status ${res.status}`);
}
