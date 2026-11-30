"""Service `billing`.

Owner: budi
"""
from svc.base import BASE_MS

TIMEOUT_MS = BASE_MS * 8
RETRIES = 1


def handle(request):
    """Placeholder handler."""
    return {"service": "billing", "ok": True}
