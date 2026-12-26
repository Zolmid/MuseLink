CREATE TABLE admin_forms (
    form_id TEXT PRIMARY KEY NOT NULL,
    expires_at INTEGER NOT NULL
) STRICT;
CREATE INDEX admin_forms_expiry ON admin_forms(expires_at);
