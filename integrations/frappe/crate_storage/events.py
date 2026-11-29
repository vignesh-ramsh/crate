"""Doc events for the File doctype: copy new files into crate-vault, delete them when the File is deleted."""
import os

import frappe

from . import common


def after_insert(doc, method=None):
    if not common.enabled() or doc.is_folder or doc.get("crate_file_id"):
        return
    if (doc.file_url or "").startswith(("http://", "https://")):
        return  # a link to an external file, nothing stored locally
    frappe.enqueue(
        "crate_storage.events.push_to_crate", queue="long", timeout=3600,
        file_name=doc.name, enqueue_after_commit=True,
    )


def push_to_crate(file_name: str):
    doc = frappe.get_doc("File", file_name)
    if doc.get("crate_file_id"):
        return
    local = doc.get_full_path()
    if not os.path.exists(local):
        frappe.log_error(f"crate_storage: {local} not found", "crate_storage")
        return
    crate = common.client()
    private = bool(doc.is_private)
    path = common.vault_path(doc)
    if os.path.getsize(local) > common.large_file_bytes():
        meta = crate.upload_resumable(path, local, private=private, filename=doc.file_name)
    else:
        meta = crate.upload(path, local, private=private, filename=doc.file_name)
    frappe.db.set_value("File", file_name, "crate_file_id", meta["id"], update_modified=False)
    frappe.db.commit()


def on_trash(doc, method=None):
    fid = doc.get("crate_file_id")
    if fid and common.enabled():
        frappe.enqueue("crate_storage.events.delete_from_crate", queue="short", crate_file_id=fid,
                       enqueue_after_commit=True)


def delete_from_crate(crate_file_id: str):
    from .crate_client import CrateError
    try:
        common.client().delete(crate_file_id)
    except CrateError as e:
        if e.status != 404:  # already gone is fine
            raise


def backfill(batch: int = 200):
    """Queue existing local Files for upload, `batch` at a time (run repeatedly until it prints 0):

        bench --site <site> execute crate_storage.events.backfill

    Try on a staging copy first. Local copies are NOT removed.
    """
    names = frappe.get_all(
        "File",
        filters={"crate_file_id": ["is", "not set"], "is_folder": 0, "file_url": ["like", "/%"]},
        pluck="name", limit=batch,
    )
    for name in names:
        frappe.enqueue("crate_storage.events.push_to_crate", queue="long", timeout=3600, file_name=name)
    print(len(names))
