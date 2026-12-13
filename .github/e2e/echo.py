#!/usr/bin/env python3
"""Сайт e2e-стенда шлюза: отвечает адресом, с которого к нему пришли."""

import argparse
import http.server
import socket
import threading


def server_for(host, port, handler):
    family = socket.AF_INET6 if ":" in host else socket.AF_INET

    class Server(http.server.ThreadingHTTPServer):
        address_family = family

        def server_bind(self):
            if family == socket.AF_INET6:
                # Отдельный IPv6-сокет: IPv4 остаётся на своём сервере.
                self.socket.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 1)
            super().server_bind()

    return Server((host, port), handler)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--host", default="0.0.0.0")
    parser.add_argument("--port", type=int, default=80)
    parser.add_argument("--label", default="")
    parser.add_argument(
        "--ipv6",
        action="store_true",
        help="Слушать ещё и IPv6 на том же порту (проверка утечки IPv6).",
    )
    args = parser.parse_args()

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            body = f"{args.label}{self.client_address[0]}\n".encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/plain; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *_):
            pass

    servers = [server_for(args.host, args.port, Handler)]
    if args.ipv6:
        servers.append(server_for("::", args.port, Handler))
    for server in servers[1:]:
        threading.Thread(target=server.serve_forever, daemon=True).start()
    servers[0].serve_forever()


if __name__ == "__main__":
    main()
