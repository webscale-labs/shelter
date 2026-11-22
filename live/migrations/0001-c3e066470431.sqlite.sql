-- The migration of the live tables to the schema snapshot 1, which `treat live snapshot` wrote.
CREATE TABLE "projects" (
    "id" TEXT NOT NULL PRIMARY KEY,
    "path" TEXT NOT NULL,
    "description" TEXT NOT NULL,
    "default_bookmark" TEXT NOT NULL,
    "created_at" TEXT NOT NULL,
    "op_seq" INTEGER NOT NULL,
    "updated_at" TEXT NOT NULL,
    "_sequence" INTEGER NOT NULL,
    "_deleted" TEXT,
    "_columns" TEXT NOT NULL
);
CREATE INDEX "treat_live_index_d4c3efc23a9da49c" ON "projects" ("path");
