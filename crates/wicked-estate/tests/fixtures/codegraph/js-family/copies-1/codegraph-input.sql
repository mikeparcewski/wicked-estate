-- TRANSFORMED RECORDED CODEGRAPH INPUT; not newly recorded bundle output or Estate projection rows.
BEGIN TRANSACTION;
CREATE TABLE edges (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    source TEXT NOT NULL,
    target TEXT NOT NULL,
    kind TEXT NOT NULL,
    metadata TEXT, -- JSON object
    line INTEGER,
    col INTEGER,
    provenance TEXT DEFAULT NULL,
    FOREIGN KEY (source) REFERENCES nodes(id) ON DELETE CASCADE,
    FOREIGN KEY (target) REFERENCES nodes(id) ON DELETE CASCADE
);
CREATE TABLE files (
    path TEXT PRIMARY KEY,
    content_hash TEXT NOT NULL,
    language TEXT NOT NULL,
    size INTEGER NOT NULL,
    modified_at INTEGER NOT NULL,
    indexed_at INTEGER NOT NULL,
    node_count INTEGER DEFAULT 0,
    errors TEXT, -- JSON array
    generated INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE nodes (
    id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    name TEXT NOT NULL,
    qualified_name TEXT NOT NULL,
    file_path TEXT NOT NULL,
    language TEXT NOT NULL,
    start_line INTEGER NOT NULL,
    end_line INTEGER NOT NULL,
    start_column INTEGER NOT NULL,
    end_column INTEGER NOT NULL,
    docstring TEXT,
    signature TEXT,
    visibility TEXT,
    is_exported INTEGER DEFAULT 0,
    is_async INTEGER DEFAULT 0,
    is_static INTEGER DEFAULT 0,
    is_abstract INTEGER DEFAULT 0,
    decorators TEXT, -- JSON array
    type_parameters TEXT, -- JSON array
    return_type TEXT, -- normalized return/result type name (e.g. C++ method return, for receiver-type inference)
    updated_at INTEGER NOT NULL
);
CREATE TABLE unresolved_refs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    from_node_id TEXT NOT NULL,
    reference_name TEXT NOT NULL,
    reference_kind TEXT NOT NULL,
    line INTEGER NOT NULL,
    col INTEGER NOT NULL,
    candidates TEXT, -- JSON array
    file_path TEXT NOT NULL DEFAULT '',
    language TEXT NOT NULL DEFAULT 'unknown',
    status TEXT NOT NULL DEFAULT 'pending',
    name_tail TEXT NOT NULL DEFAULT '',
    FOREIGN KEY (from_node_id) REFERENCES nodes(id) ON DELETE CASCADE
);
INSERT INTO "files" VALUES('src/js/main.js','108e3a236bdfafac703294fa9789660688d218bd6433dc0651ee1529ec8895cb','javascript',105,1795619162543.3335,1795619179954,2,NULL,0);
INSERT INTO "files" VALUES('src/js/sum.js','368b4edab62fcadb8e167c6dfd6ef852ebb2bd8d887759de6fdc7e202b955a5e','javascript',92,1795619162550.4722,1795619179954,2,NULL,0);
INSERT INTO "files" VALUES('src/js/sum.cjs','368b4edab62fcadb8e167c6dfd6ef852ebb2bd8d887759de6fdc7e202b955a5e','javascript',92,1795619162550.4722,1795619179954,2,NULL,0);
INSERT INTO "nodes" VALUES('file:src/js/main.js','file','main.js','src/js/main.js','src/js/main.js','javascript',1,8,0,0,NULL,NULL,NULL,0,0,0,0,NULL,NULL,NULL,1795619179953);
INSERT INTO "nodes" VALUES('function:92a69299d8ea63e456f0b538dc6b19f8','function','run','run','src/js/main.js','javascript',3,5,0,1,NULL,'(xs)',NULL,0,0,0,0,NULL,NULL,NULL,1795619179953);
INSERT INTO "nodes" VALUES('file:src/js/sum.js','file','sum.js','src/js/sum.js','src/js/sum.js','javascript',1,5,0,0,NULL,NULL,NULL,0,0,0,0,NULL,NULL,NULL,1795619179953);
INSERT INTO "nodes" VALUES('function:abca4f679782194f5335e769ff3b22de','function','total','total','src/js/sum.js','javascript',1,3,0,1,NULL,'(xs)',NULL,0,0,0,0,NULL,NULL,NULL,1795619179953);
INSERT INTO "nodes" VALUES('file:src/js/sum.cjs','file','sum.cjs','src/js/sum.cjs','src/js/sum.cjs','javascript',1,5,0,0,NULL,NULL,NULL,0,0,0,0,NULL,NULL,NULL,1795619179953);
INSERT INTO "nodes" VALUES('fixture:js-total-cjs','function','total','total','src/js/sum.cjs','javascript',1,3,0,1,NULL,'(xs)',NULL,0,0,0,0,NULL,NULL,NULL,1795619179953);
INSERT INTO "edges" VALUES(35,'file:src/js/main.js','function:92a69299d8ea63e456f0b538dc6b19f8','contains',NULL,NULL,NULL,NULL);
INSERT INTO "edges" VALUES(36,'file:src/js/sum.js','function:abca4f679782194f5335e769ff3b22de','contains',NULL,NULL,NULL,NULL);
INSERT INTO "edges" VALUES(106,'file:src/js/main.js','file:src/js/sum.js','imports','{"confidence":0.9,"resolvedBy":"import","refName":"./sum"}',1,18,NULL);
INSERT INTO "edges" VALUES(135,'function:92a69299d8ea63e456f0b538dc6b19f8','function:abca4f679782194f5335e769ff3b22de','calls','{"confidence":0.9,"resolvedBy":"import","refName":"total"}',4,9,NULL);
INSERT INTO "edges" VALUES(136,'file:src/js/main.js','function:92a69299d8ea63e456f0b538dc6b19f8','references','{"confidence":0.95,"resolvedBy":"function-ref","refName":"run","refKind":"function_ref","fnRef":true}',7,19,NULL);
INSERT INTO "edges" VALUES(137,'file:src/js/sum.js','function:abca4f679782194f5335e769ff3b22de','references','{"confidence":0.95,"resolvedBy":"function-ref","refName":"total","refKind":"function_ref","fnRef":true}',5,19,NULL);
INSERT INTO "edges" VALUES(174,'file:src/js/sum.cjs','fixture:js-total-cjs','contains',NULL,NULL,NULL,NULL);
INSERT INTO "edges" VALUES(175,'file:src/js/sum.cjs','fixture:js-total-cjs','references','{"confidence":0.95,"resolvedBy":"function-ref","refName":"total","refKind":"function_ref","fnRef":true}',5,19,NULL);
INSERT INTO "unresolved_refs" VALUES(19,'file:src/js/main.js','require','calls',1,18,NULL,'src/js/main.js','javascript','failed','require');
INSERT INTO "unresolved_refs" VALUES(23,'function:abca4f679782194f5335e769ff3b22de','xs.reduce','calls',2,9,NULL,'src/js/sum.js','javascript','failed','reduce');
INSERT INTO "unresolved_refs" VALUES(56,'fixture:js-total-cjs','xs.reduce','calls',2,9,NULL,'src/js/sum.cjs','javascript','failed','reduce');
DELETE FROM "sqlite_sequence";
INSERT INTO "sqlite_sequence" VALUES('edges',175);
INSERT INTO "sqlite_sequence" VALUES('unresolved_refs',56);
COMMIT;
