use crate::{BlockingBuild, ErrorClass, Presence, StoreError, state::Shape};
use batter_sqlx::PgScopedSql;
use sqlx::Row;

pub(crate) struct Declaration {
    kind: String,
    value_type: String,
    pub(crate) restricted: bool,
    pub(crate) coordinated: bool,
}
impl Declaration {
    pub(crate) fn shape(&self) -> Result<Shape, StoreError> {
        Shape::from_tags(&self.kind, &self.value_type)
    }
}

pub(crate) struct Declarer {
    build: String,
    pub(crate) presence: Presence,
    pub(crate) row_encoding: i16,
    pub(crate) kind: String,
    pub(crate) value_type: String,
    pub(crate) variants: Vec<String>,
}
impl Declarer {
    pub(crate) fn shape(&self) -> Result<Shape, StoreError> {
        Shape::from_tags(&self.kind, &self.value_type)
    }

    pub(crate) fn blocking(&self) -> BlockingBuild {
        BlockingBuild {
            build: self.build.clone(),
            presence: self.presence,
        }
    }
}

pub(crate) enum Process {
    Active(Declarer),
    Stopped,
}

pub(crate) struct Declared {
    pub(crate) ahead: Option<i64>,
    pub(crate) declarations: Vec<Declaration>,
    pub(crate) processes: Vec<Process>,
    pub(crate) manifests: Vec<String>,
}
impl Declared {
    pub(crate) fn active(&self) -> impl Iterator<Item = &Declarer> {
        self.processes.iter().filter_map(|process| match process {
            Process::Active(declarer) => Some(declarer),
            Process::Stopped => None,
        })
    }

    pub(crate) fn running_shape(&self) -> Option<Result<Shape, StoreError>> {
        self.active()
            .min_by_key(|declarer| declarer.presence != Presence::Live)
            .map(Declarer::shape)
    }

    pub(crate) async fn read(
        sql: &mut PgScopedSql<'_>,
        key: &str,
        head: i64,
    ) -> Result<Self, StoreError> {
        // Heartbeats bypass the counter lock. One statement keeps declarations, process rows
        // and the version bound on the same snapshot.
        let rows = sqlx::query(
            "WITH fleet AS ( \
                SELECT max(snapshot_version) AS ahead FROM flags.flag_processes \
                WHERE stopped_at IS NULL AND expires_at > statement_timestamp() \
                    AND snapshot_source = 'control_plane' AND snapshot_version > $2 \
                    AND snapshot_version - $2 < $3 \
             ), declared AS ( \
             SELECT e.manifest_digest, e.kind, e.value_type, \
                greatest(c.last_referenced_at, max(p.last_seen_at) OVER catalog) AS last_reference, \
                e.only_in IS NOT NULL AS restricted, \
                e.flip_discipline = 'coordinated' AS coordinated, e.variants, \
                p.process_id IS NOT NULL AS declaring, p.build, p.row_encoding, \
                row_number() OVER (ORDER BY p.build, p.process_id) AS process_order, \
                CASE WHEN p.process_id IS NULL THEN NULL WHEN p.stopped_at IS NOT NULL THEN 'stopped' \
                    WHEN p.expires_at > statement_timestamp() THEN 'live' ELSE 'silent' END AS presence, \
                CASE WHEN row_number() OVER catalog = 1 \
                    AND bool_or(p.process_id IS NOT NULL AND p.stopped_at IS NULL) OVER catalog \
                    THEN c.manifest::text END AS manifest \
             FROM flags.flag_catalog_entries e \
             JOIN flags.flag_catalogs c ON c.manifest_digest = e.manifest_digest \
             LEFT JOIN flags.flag_processes p ON p.manifest_digest = e.manifest_digest \
             WHERE e.key = $1 \
             WINDOW catalog AS (PARTITION BY e.manifest_digest) \
             ) \
             SELECT fleet.ahead, d.* FROM fleet LEFT JOIN declared d ON true \
             ORDER BY d.last_reference DESC, d.manifest_digest",
        )
        .bind(key)
        .bind(head)
        .bind(crate::MAX_VERSION_JUMP)
        .fetch_all(sql.executor())
        .await?;
        let mut declarations = Vec::new();
        let mut processes = Vec::new();
        let mut manifests = Vec::new();
        let mut catalog: Option<Vec<u8>> = None;
        let mut ahead = None;
        for row in rows {
            ahead = row.try_get("ahead")?;
            let Some(digest) = row.try_get::<Option<Vec<u8>>, _>("manifest_digest")? else {
                continue;
            };
            if catalog.as_ref() != Some(&digest) {
                declarations.push(Declaration {
                    kind: row.try_get("kind")?,
                    value_type: row.try_get("value_type")?,
                    restricted: row.try_get("restricted")?,
                    coordinated: row.try_get("coordinated")?,
                });
                catalog = Some(digest.clone());
            }
            if let Some(manifest) = row.try_get::<Option<String>, _>("manifest")? {
                manifests.push((digest, manifest));
            }
            if !row.try_get::<bool, _>("declaring")? {
                continue;
            }
            let order: i64 = row.try_get("process_order")?;
            let presence = match row.try_get::<&str, _>("presence")? {
                "live" => Presence::Live,
                "silent" => Presence::Silent,
                "stopped" => {
                    processes.push((order, Process::Stopped));
                    continue;
                }
                _ => return Err(StoreError::classified(ErrorClass::InvalidData)),
            };
            processes.push((
                order,
                Process::Active(Declarer {
                    build: row.try_get("build")?,
                    presence,
                    row_encoding: row.try_get("row_encoding")?,
                    kind: row.try_get("kind")?,
                    value_type: row.try_get("value_type")?,
                    variants: row.try_get("variants")?,
                }),
            ));
        }
        // The database orders builds by its own collation.
        processes.sort_by_key(|(order, _)| *order);
        manifests.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(Self {
            ahead,
            declarations,
            processes: processes.into_iter().map(|(_, p)| p).collect(),
            manifests: manifests.into_iter().map(|(_, m)| m).collect(),
        })
    }
}
