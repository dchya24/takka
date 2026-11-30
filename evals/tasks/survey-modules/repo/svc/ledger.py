"""Service `ledger`.

Owner: lina
"""
from svc.base import BASE_MS

TIMEOUT_MS = BASE_MS * 2
RETRIES = 5


def handle(request):
    """Placeholder handler."""
    return {"service": "ledger", "ok": True}
