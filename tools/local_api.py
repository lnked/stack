"""Shared loopback transport. Ignore proxies and never follow redirects."""

import json
from http.client import HTTPConnection


def request(port, path, body=None):
    connection = HTTPConnection("127.0.0.1", port, timeout=20)
    try:
        if body is None:
            connection.request("GET", path)
        else:
            connection.request(
                "POST", path, json.dumps(body), {"Content-Type": "application/json"}
            )
        response = connection.getresponse()
        data = json.load(response)
        if response.status not in (200, 201):
            raise ValueError(data.get("error", "Stack request failed"))
        return data
    finally:
        connection.close()
