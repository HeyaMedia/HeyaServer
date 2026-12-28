//! What an administrator says that a device can or cannot play. It wins over
//! what the app says, both ways.

use super::*;

/// Null leaves it to the app.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema, sqlx::FromRow,
)]
#[serde(default, deny_unknown_fields)]
pub(in crate::http) struct Abilities {
    pub av1: Option<bool>,
    pub hevc: Option<bool>,
    pub ten_bit: Option<bool>,
    /// HDR10, HLG and Dolby Vision.
    pub hdr: Option<bool>,
    pub dts: Option<bool>,
    pub truehd: Option<bool>,
    /// The tallest picture: 480, 720, 1080, 1440 or 2160.
    pub max_height: Option<i32>,
}

impl Abilities {
    pub(in crate::http) fn video(&self, codec: &str) -> Option<bool> {
        match codec {
            "av1" => self.av1,
            "hevc" => self.hevc,
            _ => None,
        }
    }

    pub(in crate::http) fn sound(&self, codec: &str) -> Option<bool> {
        match codec {
            "dts" => self.dts,
            "truehd" | "mlp" => self.truehd,
            _ => None,
        }
    }

    /// Those of the device behind a sign-in.
    pub(in crate::http) async fn of(pool: &PgPool, session: Uuid) -> sqlx::Result<Self> {
        let found = sqlx::query_as(
            "SELECT d.av1,d.hevc,d.ten_bit,d.hdr,d.dts,d.truehd,d.max_height
             FROM account_sessions s JOIN device_abilities d ON d.account_id=s.account_id
               AND d.app=coalesce(s.app,'') AND d.device_name=s.device_name
             WHERE s.id=$1",
        )
        .bind(session)
        .fetch_optional(pool)
        .await?;
        Ok(found.unwrap_or_default())
    }

    /// Keep them for the device behind a sign-in. False when it has no name.
    pub(in crate::http) async fn keep(
        &self,
        conn: &mut sqlx::PgConnection,
        session: Uuid,
    ) -> sqlx::Result<bool> {
        let (account, app, name): (Uuid, String, Option<String>) = sqlx::query_as(
            "SELECT account_id,coalesce(app,''),device_name FROM account_sessions
             WHERE id=$1 AND revoked_at IS NULL AND expires_at>now()",
        )
        .bind(session)
        .fetch_one(&mut *conn)
        .await?;
        let Some(name) = name else {
            return Ok(false);
        };
        if *self == Self::default() {
            sqlx::query(
                "DELETE FROM device_abilities WHERE account_id=$1 AND app=$2 AND device_name=$3",
            )
            .bind(account)
            .bind(app)
            .bind(name)
            .execute(conn)
            .await?;
            return Ok(true);
        }
        sqlx::query(
            "INSERT INTO device_abilities(account_id,app,device_name,av1,hevc,ten_bit,hdr,dts,truehd,max_height)
             VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)
             ON CONFLICT(account_id,app,device_name) DO UPDATE SET av1=excluded.av1,hevc=excluded.hevc,
                ten_bit=excluded.ten_bit,hdr=excluded.hdr,dts=excluded.dts,truehd=excluded.truehd,
                max_height=excluded.max_height,updated_at=now()",
        )
        .bind(account)
        .bind(app)
        .bind(name)
        .bind(self.av1)
        .bind(self.hevc)
        .bind(self.ten_bit)
        .bind(self.hdr)
        .bind(self.dts)
        .bind(self.truehd)
        .bind(self.max_height)
        .execute(conn)
        .await?;
        Ok(true)
    }
}
