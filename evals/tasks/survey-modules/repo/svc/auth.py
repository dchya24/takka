"""Service `auth`.

Owner: ana
"""
from svc.base import BASE_MS

TIMEOUT_MS = BASE_MS * 7
RETRIES = 2


def handle(request):
    """Placeholder handler."""
    return {"service": "auth", "ok": True}
