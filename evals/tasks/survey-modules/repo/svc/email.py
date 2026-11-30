"""Service `email`.

Owner: eko
"""
from svc.base import BASE_MS

TIMEOUT_MS = BASE_MS * 2
RETRIES = 5


def handle(request):
    """Placeholder handler."""
    return {"service": "email", "ok": True}
