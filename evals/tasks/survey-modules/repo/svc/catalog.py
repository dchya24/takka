"""Service `catalog`.

Owner: citra
"""
from svc.base import BASE_MS

TIMEOUT_MS = BASE_MS * 3
RETRIES = 5


def handle(request):
    """Placeholder handler."""
    return {"service": "catalog", "ok": True}
