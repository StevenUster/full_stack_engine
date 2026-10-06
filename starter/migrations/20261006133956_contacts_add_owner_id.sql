ALTER TABLE "contacts" ADD COLUMN "owner_id" INTEGER REFERENCES "users"("id") ON DELETE SET NULL;

CREATE INDEX "idx_contacts_owner_id" ON "contacts" ("owner_id");
