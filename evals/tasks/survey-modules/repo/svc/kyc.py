"""Service `kyc`.

Owner: kiki
"""
from svc.base import BASE_MS

TIMEOUT_MS = BASE_MS * 3
RETRIES = 2


def handle(request):
    """Placeholder handler."""
    return {"service": "kyc", "ok": True}
