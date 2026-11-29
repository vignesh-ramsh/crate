"""Settings and the shared client. Configure in sites/<site>/site_config.json (or common_site_config.json):

    "crate_url": "https://files.example.com",
    "crate_api_key": "<your API key>",
    "crate_large_file_bytes": 52428800        # optional: use resumable upload above this size
"""
import re

import frappe

from .crate_client import CrateClient

_MB50 = 50 * 1024 * 1024


def enabled() -> bool:
    return bool(frappe.conf.get("crate_url") and frappe.conf.get("crate_api_key"))


def client() -> CrateClient:
    return CrateClient(frappe.conf.crate_url, frappe.conf.crate_api_key, timeout=60)


def large_file_bytes() -> int:
    return int(frappe.conf.get("crate_large_file_bytes") or _MB50)


def slug(value: str, default: str = "misc") -> str:
    """crate-vault path segments: [A-Za-z0-9][A-Za-z0-9._-]{0,63}"""
    s = re.sub(r"[^A-Za-z0-9._-]+", "-", value or "").strip("-._")[:64]
    return s or default


def vault_path(doc) -> str:
    """<site>/<doctype>: two levels (the vault allows three)."""
    return f"{slug(frappe.local.site, 'site')}/{slug(doc.attached_to_doctype or 'unattached')}"
