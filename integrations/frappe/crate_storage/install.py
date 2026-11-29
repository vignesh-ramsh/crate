import frappe
from frappe.custom.doctype.custom_field.custom_field import create_custom_field


def after_install():
    create_custom_field("File", {
        "fieldname": "crate_file_id", "label": "Crate File ID", "fieldtype": "Data",
        "read_only": 1, "no_copy": 1, "hidden": 0, "insert_after": "file_url",
        "unique": 0, "search_index": 1,
    })
    frappe.db.commit()
