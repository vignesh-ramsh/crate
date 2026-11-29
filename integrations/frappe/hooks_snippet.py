# Add to your Frappe app's hooks.py
app_name = "crate_storage"

after_install = "crate_storage.install.after_install"

doc_events = {
    "File": {
        "after_insert": "crate_storage.events.after_insert",
        "on_trash": "crate_storage.events.on_trash",
    }
}
