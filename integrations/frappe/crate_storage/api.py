"""Whitelisted endpoints. Frappe checks permissions here; crate-vault only hands out the bytes.

    GET /api/method/crate_storage.api.download?file_name=<File name>        -> 302 to a temporary URL
    GET /api/method/crate_storage.api.get_link?file_name=...&original=0     -> {"message": {"url": ...}}
"""
import frappe
from frappe import _

from . import common


def _file_with_access(file_name: str):
    doc = frappe.get_doc("File", file_name)
    doc.check_permission("read")  # same rule Frappe applies to the attached document
    return doc


@frappe.whitelist()
def get_link(file_name: str, original: int = 0, size: str | None = None, ttl_secs: int = 120) -> dict:
    """Mint a temporary URL for a File the current user may read.
    Images/videos return a thumbnail unless original=1."""
    doc = _file_with_access(file_name)
    fid = doc.get("crate_file_id")
    if not fid:
        frappe.throw(_("This file is not stored in crate-vault"), frappe.DoesNotExistError)
    # ttl_secs always given: a public file then gets a temporary link too, never an unrevocable permanent URL
    link = common.client().create_link(fid, ttl_secs=int(ttl_secs), original=bool(int(original)), size=size)
    return {"url": link["url"], "expires_at": link["expires_at"]}


@frappe.whitelist()
def download(file_name: str):
    """Permission check, then redirect the browser to a fresh temporary URL (original file)."""
    doc = _file_with_access(file_name)
    if not doc.get("crate_file_id"):
        # Not migrated yet: fall back to Frappe's own handling.
        frappe.local.response["type"] = "redirect"
        frappe.local.response["location"] = doc.file_url
        return
    url = get_link(file_name, original=1, ttl_secs=60)["url"]
    frappe.local.response["type"] = "redirect"
    frappe.local.response["location"] = url
