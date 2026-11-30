"""Service `delivery`.

Owner: dewi
"""
from svc.base import BASE_MS

TIMEOUT_MS = BASE_MS * 3
RETRIES = 3


def handle(request):
    """Placeholder handler."""
    return {"service": "delivery", "ok": True}
