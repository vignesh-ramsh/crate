"""Doc events for the File doctype: copy new files into crate-vault, delete them when the last File that
uses them is deleted.

Frappe's own identifier of a file is its `file_url` (e.g. `/private/files/vp.jpeg`). It is passed to
crate-vault as the file's `id`, so the stored file can be addressed by it from then on. Frappe lets
several File documents share one `file_url` (identical content is stored once); uploading the same id
with the same content again simply returns the file that is already there.
"""
import os

import frappe

from . import common
from .crate_client import CrateError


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
    # Resumable by default: a failed or interrupted job continues where it stopped when it is retried.
    meta = common.client().upload(
        common.vault_path(doc), local, id=doc.file_url, private=bool(doc.is_private), filename=doc.file_name,
    )
    frappe.db.set_value("File", file_name, "crate_file_id", meta["file_id"], update_modified=False)
    frappe.db.commit()


def on_trash(doc, method=None):
    fid = doc.get("crate_file_id")
    if not fid or not common.enabled():
        return
    # Another File document may point at the same stored file (shared file_url): keep it for that one.
    if frappe.db.count("File", {"crate_file_id": fid, "name": ["!=", doc.name]}):
        return
    frappe.enqueue("crate_storage.events.delete_from_crate", queue="short", crate_file_id=fid,
                   enqueue_after_commit=True)


def delete_from_crate(crate_file_id: str):
    try:
        common.client().delete(crate_file_id)    # soft delete: the server purges it after its retention period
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
