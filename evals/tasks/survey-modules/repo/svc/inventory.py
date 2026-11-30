"""Service `inventory`.

Owner: indra
"""
from svc.base import BASE_MS

TIMEOUT_MS = BASE_MS * 5
RETRIES = 1


def handle(request):
    """Placeholder handler."""
    return {"service": "inventory", "ok": True}
