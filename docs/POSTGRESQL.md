# Protect a PostgreSQL database

Register a PostgreSQL database as an Export source to keep a logical copy of its schema and data in the encrypted Airgap repository. This workflow covers PostgreSQL 12–18 on a reachable server, including Amazon RDS for PostgreSQL and Azure Database for PostgreSQL Flexible Server. It can run alongside [provider snapshots](CLOUD.md). Those snapshots keep their data in the cloud while this job writes a PostgreSQL custom archive into Airgap.

## Pin the source and provision access

On the selected database, have a database administrator create the identity table. Generate a fresh UUID for this database and replace the sample value. Keep the schema owned by the administrator. Grant the backup role read access to the identity and to the database objects and data that PostgreSQL's dump client needs.

```sql
CREATE SCHEMA airgap_backup;
CREATE TABLE airgap_backup.identity (source_id uuid PRIMARY KEY);
INSERT INTO airgap_backup.identity VALUES ('853fffe7-af08-4902-9266-b6a8f91a7a2f');
REVOKE ALL ON SCHEMA airgap_backup FROM PUBLIC;
REVOKE ALL ON airgap_backup.identity FROM PUBLIC;
GRANT USAGE ON SCHEMA airgap_backup TO airgap_reader;
GRANT SELECT ON airgap_backup.identity TO airgap_reader;
SELECT oid, datname FROM pg_catalog.pg_database WHERE datname = current_database();
SHOW server_version_num;
```

Keep exactly one row in the table. Rotate the marker before enrolling a clone or replacement database, including one restored from this archive. Use the primary server endpoint so the capture can include unlogged tables. The capture checks the role, database name, OID, UUID and major version inside the same read-only snapshot used by `pg_dump`. Physical failover can preserve the original identity when the endpoint, database OID and UUID stay the same.

On the Airgap server install PostgreSQL clients with a matching `pg_dump` and `pg_restore` major version at least as new as the source. Airgap prefers the source major under `/usr/lib/postgresql/<major>/bin` when available. It otherwise looks for the highest supported version-specific installation or the system clients. Prefer the source major for same-version restores. If using a newer client, rehearse recovery into a server compatible with that client. [PostgreSQL pg_dump compatibility](https://www.postgresql.org/docs/18/app-pgdump.html)

Create a root-owned libpq service file with mode 0600. Its parent directories must be owned by root and closed to other writers. For TCP use the database's TLS hostname and the provider's trusted root CA file, or `sslrootcert=system` if that trust store contains the required roots. Use a root-owned CA file at a regular, absolute path. Keep passwords in the separate libpq passfile, also root-owned with mode 0600. Provision or rotate authentication on the backup host. Airgap passes no password as a command argument and collects no client output for display. [PostgreSQL connection service file](https://www.postgresql.org/docs/18/libpq-pgservice.html), [Amazon RDS PostgreSQL TLS](https://docs.aws.amazon.com/AmazonRDS/latest/UserGuide/PostgreSQL.Concepts.General.SSL.html), [Azure PostgreSQL TLS](https://learn.microsoft.com/en-us/azure/postgresql/security/security-tls)

```ini
[ledger-backup]
host=ledger.db.example.test
port=5432
dbname=ledger
user=airgap_reader
sslmode=verify-full
sslrootcert=/etc/airgap/postgres/roots.pem
passfile=/etc/airgap/postgres/ledger.pgpass
```

For an on-host Unix socket use the absolute socket directory as `host`, set `sslmode=disable` and set `requirepeer` to the exact PostgreSQL operating system account. Use the corresponding `socket` endpoint with `directory`, `port` and `peer` in the site file. Only the socket path bypasses TLS. Remote TCP requires `verify-full` and checks that the active session is actually using TLS.

## Register and run

Add an [Inventory site connection](INVENTORY.md#site-connections) under `console.inventory_connections`. Use the source label `postgresql`, `rds` or `azure-postgresql`. Replace the example OID with the query result and set the observed major version. Set `identity` to the database UUID you provisioned. A PostgreSQL-only connection can omit the file spool. Create the optional recovery directory as root with mode 0700 and root-owned parents closed to other writers.

```json
{
  "platform": "export",
  "address": "ledger.db.example.test",
  "native": {
    "export": {
      "provider": "postgresql",
      "installation": "west",
      "tenant": "finance",
      "project": "ledger",
      "recovery": "/srv/airgap/ledger/recovery",
      "max_age_seconds": 86400,
      "workloads": [{
        "id": "ledger",
        "identity": "853fffe7-af08-4902-9266-b6a8f91a7a2f",
        "name": "Ledger database",
        "format": "pg-custom",
        "postgresql": {
          "service_file": "/etc/airgap/postgres/services.conf",
          "service": "ledger-backup",
          "database": "ledger",
          "database_oid": 16390,
          "user": "airgap_reader",
          "server_major": 18,
          "endpoint": {"transport":"tls","host":"ledger.db.example.test","port":5432}
        }
      }]
    }
  }
}
```

In Inventory, check and import the connection, then test backup access. Select the encrypted PostgreSQL route and add the database to a protection job. Each backup rechecks its source and runs `pg_dump` against the exported snapshot. Airgap checks the archive's catalog, decodes its data offline and verifies the encrypted repository write by reading it back. The point is dated from the start of the source transaction. Pre-existing complete files still use [Register export](EXPORTS.md#register-a-producer). The direct PostgreSQL workload takes its own dump during the job.

## Verify and rehearse a recovery

Open the point in Inventory or Restore and select Verify PostgreSQL archive. Airgap reads the exact encrypted point and decodes the archive offline. Recover PostgreSQL archive writes a new `.dump` in the private recovery directory, verifies the bytes and refuses an existing destination name. It leaves database application to an operator.

Choose a separate PostgreSQL instance for rehearsal with no production access and a fresh database. Use a specifically provisioned recovery service alias. An archive can contain executable SQL definitions, so review the source and use an isolated recovery role. Run a restore and check the actual data and application behavior. [PostgreSQL pg_restore](https://www.postgresql.org/docs/18/app-pgrestore.html)

```sh
createdb --maintenance-db='service=isolated-rehearsal' ledger_rehearsal
pg_restore --dbname='service=isolated-rehearsal dbname=ledger_rehearsal' \
  --single-transaction --exit-on-error --no-owner --no-acl \
  /srv/airgap/ledger/recovery/ledger-test.dump
```

The UTF-8 archive contains one database's logical data and definitions. Keep role and tablespace definitions, replication publications and subscriptions, extensions and foreign data under separate recovery procedures. Keep provider snapshots or a physical and WAL backup strategy when transaction-log replay or point-in-time recovery is required. A decoded archive proves readability. The isolated rehearsal proves what restored on the version and configuration used for that exercise.
