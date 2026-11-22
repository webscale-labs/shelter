-- The migration of the live tables to the schema snapshot 1, which `treat live snapshot` wrote.
CREATE TABLE "projects" (
    "id" UUID NOT NULL PRIMARY KEY,
    "path" TEXT COLLATE "C" NOT NULL,
    "description" TEXT COLLATE "C" NOT NULL,
    "default_bookmark" TEXT COLLATE "C" NOT NULL,
    "created_at" TIMESTAMPTZ NOT NULL,
    "op_seq" BIGINT NOT NULL,
    "updated_at" TIMESTAMPTZ NOT NULL,
    "_sequence" BIGINT NOT NULL,
    "_deleted" UUID,
    "_columns" JSON NOT NULL
);
CREATE INDEX "treat_live_index_d4c3efc23a9da49c" ON "projects" ("path");
