"""A stand-in for the Stripe customers API on 127.0.0.1:<port>. `cus_plain` has no coupon, so
Stripe sends `"discount": null` for it, as the real API does."""

import http.server
import json
import sys

CUSTOMERS = {
    "cus_vip": {"id": "cus_vip", "discount": {"coupon": {"percent_off": 20}}},
    "cus_plain": {"id": "cus_plain", "discount": None},
    # A mistyped coupon: more than 100 percent off. billing-svc answers 200 with a negative amount.
    "cus_promo": {"id": "cus_promo", "discount": {"coupon": {"percent_off": 150}}},
}


class Stripe(http.server.BaseHTTPRequestHandler):
    def do_GET(self) -> None:
        customer = CUSTOMERS.get(self.path.rsplit("/", 1)[-1])
        body = json.dumps(customer or {"error": {"type": "invalid_request_error"}}).encode()
        self.send_response(200 if customer else 404)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args: object) -> None:
        pass


http.server.ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), Stripe).serve_forever()
