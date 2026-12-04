CREATE TABLE mcp_documents
(
    blob_oid TEXT PRIMARY KEY NOT NULL,
    used_at  TIMESTAMP NOT NULL
);

CREATE INDEX mcp_documents_used_at ON mcp_documents (used_at);
