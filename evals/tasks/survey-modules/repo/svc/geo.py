"""Service `geo`.

Owner: gita
"""
from svc.base import BASE_MS

TIMEOUT_MS = BASE_MS * 3
RETRIES = 4


def handle(request):
    """Placeholder handler."""
    return {"service": "geo", "ok": True}
