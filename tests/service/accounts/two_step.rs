use reqwest::Method;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{Api, Postgres, Service};

const STATUS: &str = "/v1/account/two-step";
const CONFIRM: &str = "/v1/account/two-step/confirm";
const RENEW: &str = "/v1/account/two-step/recovery-codes";
const OFF: &str = "/v1/account/two-step/off";
const LOGIN: &str = "/v1/sessions";
const CURRENT: &str = "/v1/sessions/current";

fn text(value: &Value) -> &str {
    value.as_str().expect("text")
}

fn code(secret: &Value, step: i64) -> String {
    use ring::hmac;
    let mut secret_bytes = Vec::new();
    let mut bits = 0u16;
    let mut count = 0;
    for byte in text(secret).bytes() {
        let digit = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567"
            .iter()
            .position(|&b| b == byte)
            .unwrap();
        bits = bits << 5 | digit as u16;
        count += 5;
        if count >= 8 {
            count -= 8;
            secret_bytes.push((bits >> count) as u8);
        }
    }
    assert_eq!(secret_bytes.len(), 20);
    let key = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, &secret_bytes);
    let tag = hmac::sign(&key, &step.to_be_bytes());
    let bytes = tag.as_ref();
    let offset = usize::from(bytes[19] & 15);
    let value = u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap()) & 0x7fff_ffff;
    format!("{:06}", value % 1_000_000)
}

/// Leave room for password checks before the time window moves.
async fn step(db: &PgPool) -> i64 {
    loop {
        let seconds: i64 =
            sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
                .fetch_one(db)
                .await
                .unwrap();
        if seconds % 30 < 23 {
            return seconds / 30;
        }
        tokio::time::sleep(std::time::Duration::from_secs((30 - seconds % 30) as u64)).await;
    }
}

async fn start(api: &Api<'_>, credentials: &Value, expected: u16) -> Value {
    api.request(
        Method::POST,
        STATUS,
        Some(&json!({"password":credentials["password"]})),
        expected,
    )
    .await
}

pub(super) async fn enable(api: &Api<'_>, credentials: &Value, db: &PgPool) -> (Value, Value) {
    let setup = start(api, credentials, 200).await;
    let made = api
        .request(
            Method::POST,
            CONFIRM,
            Some(&json!({"code":code(&setup["secret"], step(db).await - 1)})),
            200,
        )
        .await;
    (setup["secret"].clone(), made["recovery_codes"].clone())
}

fn sign_in_body(credentials: &Value, code: Value) -> Value {
    json!({"username":credentials["username"],"password":credentials["password"],"code":code})
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn two_step_setup_and_sign_in() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let credentials = service.create_account("two-step né", false).await;
    let other = service.create_account("another-viewer", false).await;
    let running = service.start("serve").await;
    let owner = Api::login(&service, &running, &credentials).await;
    let other_api = Api::login(&service, &running, &other).await;
    let public = Api::public(&service, &running);
    let disabled = json!({"enabled":false,"since":null,"recovery_codes_left":0});
    assert_eq!(owner.get(STATUS).await, disabled);
    let bad = owner
        .request(
            Method::POST,
            STATUS,
            Some(&json!({"password":"wrong"})),
            403,
        )
        .await;
    assert_eq!(bad["code"], "wrong_password");
    let expired = start(&owner, &credentials, 200).await;
    assert!(text(&expired["uri"]).starts_with("otpauth://totp/Heya:two%2Dstep%20n%C3%A9?secret="));
    assert!(text(&expired["uri"]).ends_with("&issuer=Heya"));
    assert_eq!(owner.get(STATUS).await, disabled);
    Api::login(&service, &running, &credentials).await;
    sqlx::query("UPDATE account_two_step SET started_at=now()-interval '16 minutes'")
        .execute(&db)
        .await
        .unwrap();
    let ended = owner
        .request(Method::POST, CONFIRM, Some(&json!({"code":"bad"})), 409)
        .await;
    assert_eq!(ended["code"], "setup_ended");
    let pending = start(&owner, &credentials, 200).await;
    assert_ne!(pending["secret"], expired["secret"]);
    let setup = start(&owner, &credentials, 200).await;
    assert_ne!(setup["secret"], pending["secret"]);
    let secret = &setup["secret"];
    let refused = other_api
        .request(
            Method::POST,
            CONFIRM,
            Some(&json!({"code":code(secret,step(&db).await)})),
            409,
        )
        .await;
    assert_eq!(refused["code"], "setup_ended");
    let stored: String = sqlx::query_scalar("SELECT sealed FROM account_two_step")
        .fetch_one(&db)
        .await
        .unwrap();
    assert!(!stored.contains(text(secret)));
    let wrong = owner
        .request(Method::POST, CONFIRM, Some(&json!({"code":"bad"})), 422)
        .await;
    assert_eq!(wrong["code"], "two_step_code_wrong");
    let current = step(&db).await;
    let made = owner
        .request(
            Method::POST,
            CONFIRM,
            Some(&json!({"code":code(secret,current - 1)})),
            200,
        )
        .await;
    let codes = made["recovery_codes"].as_array().unwrap();
    assert_eq!(codes.len(), 10);
    assert!(codes.iter().all(|code| text(code).len() == 19));
    let state = owner.get(STATUS).await;
    assert_eq!(state["enabled"], true);
    assert!(state["since"].is_string());
    assert_eq!(state["recovery_codes_left"], 10);
    assert_eq!(
        start(&owner, &credentials, 409).await["code"],
        "two_step_on"
    );
    assert_eq!(other_api.get(STATUS).await, disabled);

    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let body = sign_in_body(&credentials, json!(code(secret, current)));
    let ask = || http.post(running.url(LOGIN)).json(&body).send();
    let (left, right) = tokio::join!(ask(), ask());
    let mut statuses = [
        left.unwrap().status().as_u16(),
        right.unwrap().status().as_u16(),
    ];
    statuses.sort_unstable();
    assert_eq!(statuses, [200, 401]);
    assert_eq!(
        public.request(Method::POST, LOGIN, Some(&body), 401).await["code"],
        "two_step_code_wrong"
    );
    let future = sign_in_body(&credentials, json!(code(secret, current + 1)));
    public
        .request(Method::POST, LOGIN, Some(&future), 200)
        .await;

    let missing = public
        .request(Method::POST, LOGIN, Some(&credentials), 401)
        .await;
    assert_eq!(missing, json!({"code":"code_required"}));
    let malformed = sign_in_body(&credentials, json!(["not a code"]));
    assert_eq!(
        public
            .request(Method::POST, LOGIN, Some(&malformed), 401)
            .await,
        json!({"code":"two_step_code_wrong"})
    );
    let wrong_password =
        json!({"username":credentials["username"], "password":"wrong", "code":codes[0]});
    let refusal = public
        .request(Method::POST, LOGIN, Some(&wrong_password), 401)
        .await;
    assert_eq!(refusal, json!({"code":"invalid_credentials"}));
    let mut wrong_other = wrong_password;
    wrong_other["username"] = other["username"].clone();
    assert_eq!(
        public
            .request(Method::POST, LOGIN, Some(&wrong_other), 401)
            .await,
        refusal
    );

    let shown = text(&codes[0]).to_lowercase().replace('-', " ");
    let recovery = sign_in_body(&credentials, json!(shown));
    public
        .request(Method::POST, LOGIN, Some(&recovery), 200)
        .await;
    assert_eq!(
        public
            .request(Method::POST, LOGIN, Some(&recovery), 401)
            .await["code"],
        "two_step_code_wrong"
    );
    assert_eq!(owner.get(STATUS).await["recovery_codes_left"], 9);

    let renew = json!({"password":credentials["password"],"code":codes[1]});
    let renewed = owner.request(Method::POST, RENEW, Some(&renew), 200).await;
    assert_eq!(owner.get(STATUS).await["recovery_codes_left"], 10);
    let old = sign_in_body(&credentials, codes[2].clone());
    assert_eq!(
        public.request(Method::POST, LOGIN, Some(&old), 401).await["code"],
        "two_step_code_wrong"
    );
    let off = json!({"password":credentials["password"],"code":renewed["recovery_codes"][0]});
    owner.request(Method::POST, OFF, Some(&off), 204).await;
    assert_eq!(owner.get(STATUS).await, disabled);
    owner.get(CURRENT).await;
    Api::login(&service, &running, &credentials).await;

    let audit: String = sqlx::query_scalar("SELECT string_agg(a::text, ' ') FROM audit_log a")
        .fetch_one(&db)
        .await
        .unwrap();
    for action in [
        "account.two_step_on",
        "account.two_step_off",
        "account.two_step_wrong_code",
        "account.recovery_codes_made",
        "account.recovery_code_used",
    ] {
        assert!(audit.contains(action), "{action}");
    }
    assert!(!audit.contains(text(secret)));
    for recovery_code in codes {
        assert!(!audit.contains(text(recovery_code)));
    }
    running.stop().await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn two_step_limits_are_shared_and_never_charged_for_missing_codes_or_wrong_passwords() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let login = service.create_account("rate-owner", false).await;
    let running = service.start("serve").await;
    let owner = Api::login(&service, &running, &login).await;
    let (_, codes) = enable(&owner, &login, &db).await;
    let public = Api::public(&service, &running);
    let wrong = sign_in_body(&login, json!("bad"));
    // Both endpoints share the old address/name counters. A password-only
    // request, between failures, neither adds to nor resets those counters.
    for _ in 0..5 {
        let missing = public.request(Method::POST, LOGIN, Some(&login), 401).await;
        assert_eq!(missing["code"], "code_required");
        let refusal = public.request(Method::POST, LOGIN, Some(&wrong), 401).await;
        assert_eq!(refusal["code"], "two_step_code_wrong");
        let body = json!({"password":login["password"],"code":"bad"});
        let refusal = owner.request(Method::POST, OFF, Some(&body), 403).await;
        assert_eq!(refusal["code"], "two_step_code_wrong");
    }
    let refusals = public.request(Method::POST, LOGIN, Some(&wrong), 429).await;
    assert_eq!(refusals["code"], "too_many_attempts");
    let account = uuid::Uuid::parse_str(text(&owner.get(CURRENT).await["id"])).unwrap();
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE account_id=$1 AND action='account.two_step_wrong_code'",
    ).bind(account).fetch_one(&db).await.unwrap();
    assert_eq!(count, 10);
    // After a restart the address limiter is clear, and the account's rolling
    // budget still applies to every route that checks an enabled code.
    running.stop().await;
    sqlx::query(
        "INSERT INTO audit_log(account_id,action,object_type,object_key)
         SELECT $1,'account.two_step_wrong_code','account',$1::uuid::text
         FROM generate_series(1,289)",
    )
    .bind(account)
    .execute(&db)
    .await
    .unwrap();
    let running = service.start("serve").await;
    let public = Api::public(&service, &running);
    assert_eq!(
        public.request(Method::POST, LOGIN, Some(&login), 401).await["code"],
        "code_required"
    );
    let bad_password = json!({"username":login["username"],"password":"bad","code":codes[0]});
    assert_eq!(
        public
            .request(Method::POST, LOGIN, Some(&bad_password), 401)
            .await["code"],
        "invalid_credentials"
    );
    assert_eq!(
        public.request(Method::POST, LOGIN, Some(&wrong), 401).await["code"],
        "two_step_code_wrong"
    );
    let body = sign_in_body(&login, codes[0].clone());
    assert_eq!(
        public.request(Method::POST, LOGIN, Some(&body), 429).await["code"],
        "too_many_attempts"
    );
    running.stop().await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn two_step_compatible_apps_and_interactive_administration() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    sqlx::query(
        "INSERT INTO config(key,value) VALUES ('jellyfin_api','true'),('subsonic_api','true')",
    )
    .execute(&db)
    .await
    .unwrap();
    let credentials = service.create_account("device-viewer", false).await;
    let admin_credentials = service.create_account("device-admin", true).await;
    let running = service.start("serve").await;
    let owner = Api::login(&service, &running, &credentials).await;
    let admin = Api::login(&service, &running, &admin_credentials).await;
    let id = owner.get(CURRENT).await["id"].clone();
    let admin_user = format!("/v1/admin/users/{}", text(&id));
    let admin_off = format!("{admin_user}/two-step");
    let token_path = "/v1/account/tokens";
    let token = admin
        .request(
            Method::POST,
            token_path,
            Some(&json!({"name":"script"})),
            201,
        )
        .await;
    let script = Api::bearer(&service, &running, text(&token["token"]));
    let read_only = admin
        .request(
            Method::POST,
            token_path,
            Some(&json!({"name":"reader","read_only":true})),
            201,
        )
        .await;
    let reader = Api::bearer(&service, &running, text(&read_only["token"]));
    let app_password = owner
        .request(
            Method::POST,
            "/v1/account/app-passwords",
            Some(&json!({"name":"player"})),
            201,
        )
        .await;
    let (secret, codes) = enable(&owner, &credentials, &db).await;
    let (_, admin_codes) = enable(&admin, &admin_credentials, &db).await;
    owner.get(CURRENT).await;
    script.get(CURRENT).await;
    reader.get(CURRENT).await;
    for api in [&script, &reader] {
        api.request(Method::GET, STATUS, None, 403).await;
        api.request(Method::DELETE, &admin_off, None, 403).await;
    }
    owner.request(Method::DELETE, &admin_off, None, 403).await;
    let users = admin.get("/v1/admin/users").await;
    let row = users
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == id)
        .unwrap();
    assert_eq!(row["two_step"], true);

    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let app = r#"MediaBrowser Client="Test TV", Device="Den", DeviceId="test-tv", Version="1.0""#;
    let password = text(&credentials["password"]);
    let jellyfin = |password: &str| {
        http.post(running.url("/Users/AuthenticateByName"))
            .header("authorization", app)
            .json(&json!({"Username":credentials["username"],"Pw":password}))
            .send()
    };
    assert_eq!(jellyfin(password).await.unwrap().status(), 401);
    let appended = format!("{password}{}", code(&secret, step(&db).await));
    let response = jellyfin(&appended).await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(jellyfin(&appended).await.unwrap().status(), 401);

    let asked: Value = http
        .post(running.url("/QuickConnect/Initiate"))
        .header("authorization", app)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let allow = format!("/v1/devices/codes/{}", text(&asked["Code"]));
    owner.get(&allow).await;
    owner.request(Method::POST, &allow, None, 204).await;
    let connected = http
        .post(running.url("/Users/AuthenticateWithQuickConnect"))
        .header("authorization", app)
        .json(&json!({"Secret":asked["Secret"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(connected.status(), 200);

    let app_key = text(&app_password["password"]);
    let ping = async |key: &str| {
        let response = http
            .get(running.url("/rest/ping?f=json"))
            .query(&[("apiKey", key)])
            .send()
            .await
            .unwrap();
        response.json::<Value>().await.unwrap()
    };
    assert_eq!(ping(app_key).await["subsonic-response"]["status"], "ok");
    assert_eq!(
        ping(password).await["subsonic-response"]["status"],
        "failed"
    );

    let new_password = json!({"current_password":password,"password":"changed-by-owner"});
    owner
        .request(
            Method::PUT,
            "/v1/account/password",
            Some(&new_password),
            204,
        )
        .await;
    assert_eq!(owner.get(STATUS).await["enabled"], true);
    let reset = json!({"password":"changed-by-admin"});
    admin
        .request(Method::PATCH, &admin_user, Some(&reset), 204)
        .await;
    let new_login = json!({"username":credentials["username"],"password":"changed-by-admin"});
    let public = Api::public(&service, &running);
    assert_eq!(
        public
            .request(Method::POST, LOGIN, Some(&new_login), 401)
            .await["code"],
        "code_required"
    );
    let recovery = sign_in_body(&new_login, codes[0].clone());
    let new_owner = Api::login(&service, &running, &recovery).await;
    admin.request(Method::DELETE, &admin_off, None, 204).await;
    assert_eq!(new_owner.get(STATUS).await["enabled"], false);
    Api::login(&service, &running, &new_login).await;
    assert_eq!(admin.get(STATUS).await["enabled"], true);
    service
        .cli(&[
            "user",
            "disable-two-step",
            text(&admin_credentials["username"]),
        ])
        .await;
    assert_eq!(admin.get(STATUS).await["enabled"], false);
    assert_eq!(admin_codes.as_array().unwrap().len(), 10);
    running.stop().await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn two_step_migrates_an_existing_baseline() {
    let pg = Postgres::start().await;
    let (url, db) = pg.empty_database("two_step_upgrade").await;
    let mut baseline = heya_base::migrations();
    baseline
        .migrations
        .to_mut()
        .retain(|migration| migration.version == 0);
    baseline.set_ignore_missing(true);
    baseline.run(&db).await.unwrap();
    let account: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(username,password_hash) VALUES ('before-upgrade','fixture')
         RETURNING id",
    )
    .fetch_one(&db)
    .await
    .unwrap();

    let service = Service::new(url);
    service.cli(&["migrate"]).await;

    // The old baseline migrator still sees its original receipt and accepts
    // the additional migration. The existing account has no two-step row.
    baseline.run(&db).await.unwrap();
    let unchanged: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM accounts WHERE id=$1 AND username='before-upgrade')
         AND NOT EXISTS(SELECT FROM account_two_step WHERE account_id=$1)",
    )
    .bind(account)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(unchanged);
}
