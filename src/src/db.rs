use sqlx::mysql::MySqlPoolOptions;
use sqlx::MySqlPool;
use std::time::Duration;

use crate::config::AppConfig;

pub async fn create_pool(config: &AppConfig) -> Result<MySqlPool, sqlx::Error> {
    let pool = MySqlPoolOptions::new()
        .max_connections(5)
        .acquire_timeout(Duration::from_secs(20))
        .idle_timeout(Duration::from_secs(300))
        .connect(&config.database_url())
        .await?;
    Ok(pool)
}

pub async fn init_database(pool: &MySqlPool) -> Result<(), sqlx::Error> {
    setup_database(pool).await?;
    fix_database_schema(pool).await?;
    migrate_polls(pool).await?;
    create_api_keys_table(pool).await?;
    seed_components(pool).await?;
    seed_history_wiki(pool).await?;
    crate::access::store::migrate(pool).await?;
    Ok(())
}

async fn setup_database(pool: &MySqlPool) -> Result<(), sqlx::Error> {
    let tables = vec![
        r#"CREATE TABLE IF NOT EXISTS components (
            id VARCHAR(255) PRIMARY KEY,
            name VARCHAR(255) NOT NULL,
            status VARCHAR(50) NOT NULL,
            last_updated TIMESTAMP NOT NULL
        ) ENGINE=InnoDB"#,
        r#"CREATE TABLE IF NOT EXISTS users (
            id VARCHAR(255) PRIMARY KEY,
            username VARCHAR(255) UNIQUE NOT NULL,
            password_hash VARCHAR(255) NOT NULL,
            -- Superseded by the roles tables; read once by the roles migration.
            is_admin BOOLEAN DEFAULT FALSE,
            apiKeyId VARCHAR(255) NULL,
            created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
            is_member BOOLEAN DEFAULT FALSE,
            is_projallowed BOOLEAN DEFAULT FALSE,
            is_chatallowed BOOLEAN DEFAULT FALSE,
            is_og BOOLEAN DEFAULT FALSE
        ) ENGINE=InnoDB"#,
        r#"CREATE TABLE IF NOT EXISTS password_reset_sessions (
            id BIGINT AUTO_INCREMENT PRIMARY KEY,
            username VARCHAR(255) NOT NULL,
            session_token VARCHAR(255) UNIQUE NOT NULL,
            expires_at TIMESTAMP NOT NULL,
            created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
            FOREIGN KEY (username) REFERENCES users(id) ON DELETE CASCADE
        ) ENGINE=InnoDB"#,
        r#"CREATE TABLE IF NOT EXISTS user_moderation (
            id BIGINT AUTO_INCREMENT PRIMARY KEY,
            user_id VARCHAR(255) NOT NULL,
            type ENUM('1d','3d','7d','14d','perm','poison') NOT NULL,
            mod_note TEXT,
            moderated_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
            expires_at TIMESTAMP NULL,
            created_by VARCHAR(255) NOT NULL,
            incriminatory JSON NULL,
            FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
        ) ENGINE=InnoDB"#,
        r#"CREATE TABLE IF NOT EXISTS poison_hwids (
            id BIGINT AUTO_INCREMENT PRIMARY KEY,
            hwid VARCHAR(255) UNIQUE NOT NULL,
            user_id VARCHAR(255) NOT NULL,
            poisoned_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
            FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
        ) ENGINE=InnoDB"#,
        r#"CREATE TABLE IF NOT EXISTS projects (
            id VARCHAR(255) PRIMARY KEY,
            user_id VARCHAR(255) NOT NULL,
            name VARCHAR(255) NOT NULL,
            description TEXT NULL,
            created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
            FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
        ) ENGINE=InnoDB"#,
        r#"CREATE TABLE IF NOT EXISTS incidents (
            id VARCHAR(255) PRIMARY KEY,
            title VARCHAR(255) NOT NULL,
            impact VARCHAR(50) NOT NULL,
            status VARCHAR(50) NOT NULL,
            status_text TEXT,
            status_updated_at TIMESTAMP NOT NULL,
            started_at TIMESTAMP NOT NULL,
            ended_at TIMESTAMP NULL,
            created_by VARCHAR(255) NOT NULL,
            created_at TIMESTAMP NOT NULL
        ) ENGINE=InnoDB"#,
        r#"CREATE TABLE IF NOT EXISTS project_files (
            id VARCHAR(255) PRIMARY KEY,
            project_id VARCHAR(255) NOT NULL,
            filename VARCHAR(1024) NOT NULL,
            original_name VARCHAR(1024) NOT NULL,
            mime VARCHAR(255) NULL,
            size BIGINT NOT NULL,
            path TEXT NOT NULL,
            uploaded_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
            FOREIGN KEY (project_id) REFERENCES projects(id) ON DELETE CASCADE
        ) ENGINE=InnoDB"#,
        r#"CREATE TABLE IF NOT EXISTS incident_updates (
            id BIGINT AUTO_INCREMENT PRIMARY KEY,
            incident_id VARCHAR(255) NOT NULL,
            time TIMESTAMP NOT NULL,
            body TEXT NOT NULL,
            author VARCHAR(255) NOT NULL,
            FOREIGN KEY (incident_id) REFERENCES incidents(id) ON DELETE CASCADE
        ) ENGINE=InnoDB"#,
        r#"CREATE TABLE IF NOT EXISTS incident_status_history (
            id BIGINT AUTO_INCREMENT PRIMARY KEY,
            incident_id VARCHAR(255) NOT NULL,
            status VARCHAR(50) NOT NULL,
            status_text TEXT,
            status_updated_at TIMESTAMP NOT NULL,
            FOREIGN KEY (incident_id) REFERENCES incidents(id) ON DELETE CASCADE
        ) ENGINE=InnoDB"#,
        r#"CREATE TABLE IF NOT EXISTS incident_affected_components (
            incident_id VARCHAR(255) NOT NULL,
            component_id VARCHAR(255) NOT NULL,
            PRIMARY KEY (incident_id, component_id),
            FOREIGN KEY (incident_id) REFERENCES incidents(id) ON DELETE CASCADE,
            FOREIGN KEY (component_id) REFERENCES components(id)
        ) ENGINE=InnoDB"#,
        // Who ran what on the console.
        //
        // No foreign key to `users`: this outlives the account. An operator
        // whose row is deleted must not take their history with them, which is
        // the whole point of keeping one.
        r#"CREATE TABLE IF NOT EXISTS console_audit (
            id BIGINT AUTO_INCREMENT PRIMARY KEY,
            at DATETIME(3) NOT NULL,
            username VARCHAR(255) NOT NULL,
            kind VARCHAR(32) NOT NULL,
            command TEXT NOT NULL,
            target VARCHAR(255) NULL,
            outcome VARCHAR(16) NOT NULL,
            detail TEXT NULL,
            INDEX idx_console_audit_at (at),
            INDEX idx_console_audit_user (username)
        ) ENGINE=InnoDB"#,
        r#"CREATE TABLE IF NOT EXISTS meta (
            `key` VARCHAR(255) PRIMARY KEY,
            `value` TEXT
        ) ENGINE=InnoDB"#,
        r#"CREATE TABLE IF NOT EXISTS history_wiki (
            id INT UNSIGNED AUTO_INCREMENT PRIMARY KEY,
            slug VARCHAR(191) NOT NULL UNIQUE,
            content LONGTEXT NOT NULL,
            content_size INT UNSIGNED GENERATED ALWAYS AS (CHAR_LENGTH(content)) STORED,
            version INT UNSIGNED NOT NULL DEFAULT 1,
            created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
            updated_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP
        ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;"#,
        // ------------------------------------------------------------- polls
        //
        // Seven tables, and they must be created in this order: the vec runs in
        // sequence and each foreign key needs its parent to exist already.
        //
        // Whether a poll is live is never stored, only computed:
        //
        //   live: ended_at IS NULL AND (closes_at IS NULL OR closes_at > NOW(3))
        //
        // so there is no background job to run and no flag to fall out of sync
        // with the clock.
        //
        // `created_by` holds a username and has no foreign key, for the reason
        // console_audit gives above: who opened a poll should outlive the
        // account. Every other table here cascades, so deleting an account does
        // take that person's votes and exclusions with it -- which is the right
        // direction for those.
        r#"CREATE TABLE IF NOT EXISTS polls (
            id BIGINT AUTO_INCREMENT PRIMARY KEY,
            title VARCHAR(255) NOT NULL,
            description TEXT NULL,
            duration VARCHAR(16) NOT NULL,
            allow_multiple BOOLEAN NOT NULL DEFAULT FALSE,
            -- 'poll' or 'form' (crate::polls::Kind). Older installs gain it in
            -- migrate_polls, defaulting every existing poll to 'poll'.
            kind VARCHAR(16) NOT NULL DEFAULT 'poll',
            created_at DATETIME(3) NOT NULL,
            created_by VARCHAR(255) NOT NULL,
            closes_at DATETIME(3) NULL,
            ended_at DATETIME(3) NULL,
            INDEX idx_polls_open (ended_at, closes_at)
        ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4"#,
        // A form's questions. Created before poll_options because an option
        // on a form points at the question it answers.
        //
        // `min_date` and `max_date` are the window a date question accepts,
        // and are NULL on a choice question. `kind` holds a string a Rust enum
        // produces (crate::polls::QuestionKind), pinned by a test.
        r#"CREATE TABLE IF NOT EXISTS poll_questions (
            id BIGINT AUTO_INCREMENT PRIMARY KEY,
            poll_id BIGINT NOT NULL,
            position INT NOT NULL,
            kind VARCHAR(16) NOT NULL,
            prompt VARCHAR(255) NOT NULL,
            is_required BOOLEAN NOT NULL DEFAULT TRUE,
            allow_multiple BOOLEAN NOT NULL DEFAULT FALSE,
            min_date DATE NULL,
            max_date DATE NULL,
            FOREIGN KEY (poll_id) REFERENCES polls(id) ON DELETE CASCADE,
            INDEX idx_poll_questions_poll (poll_id, position)
        ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4"#,
        // `question_id` is NULL for a single poll's options and names the
        // question on a form. Older installs gain it in migrate_polls.
        r#"CREATE TABLE IF NOT EXISTS poll_options (
            id BIGINT AUTO_INCREMENT PRIMARY KEY,
            poll_id BIGINT NOT NULL,
            question_id BIGINT NULL,
            position INT NOT NULL,
            label VARCHAR(255) NOT NULL,
            FOREIGN KEY (poll_id) REFERENCES polls(id) ON DELETE CASCADE,
            CONSTRAINT fk_poll_options_question
                FOREIGN KEY (question_id) REFERENCES poll_questions(id) ON DELETE CASCADE,
            INDEX idx_poll_options_poll (poll_id, position)
        ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4"#,
        // One row per ticked audience checkbox. `audience` holds a string a
        // Rust enum produces (crate::polls::Audience) -- a unit test pins those
        // spellings, because renaming one silently splits stored polls from new
        // ones.
        r#"CREATE TABLE IF NOT EXISTS poll_audience (
            poll_id BIGINT NOT NULL,
            audience VARCHAR(16) NOT NULL,
            PRIMARY KEY (poll_id, audience),
            FOREIGN KEY (poll_id) REFERENCES polls(id) ON DELETE CASCADE
        ) ENGINE=InnoDB"#,
        r#"CREATE TABLE IF NOT EXISTS poll_exclusions (
            poll_id BIGINT NOT NULL,
            user_id VARCHAR(255) NOT NULL,
            PRIMARY KEY (poll_id, user_id),
            FOREIGN KEY (poll_id) REFERENCES polls(id) ON DELETE CASCADE,
            FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
        ) ENGINE=InnoDB"#,
        // One row per option a voter picked, so a vote can be changed: the row
        // has to be findable to be replaced. Nothing reads user_id except to
        // answer "what did *you* pick" for that same user, and to replace their
        // own ballot -- no endpoint ever discloses it.
        //
        // There is deliberately no timestamp. A vote time correlates against
        // login records and the console log, which would undo the anonymity the
        // rest of this design is paying for, and nothing here needs one.
        r#"CREATE TABLE IF NOT EXISTS poll_votes (
            poll_id BIGINT NOT NULL,
            user_id VARCHAR(255) NOT NULL,
            option_id BIGINT NOT NULL,
            PRIMARY KEY (poll_id, user_id, option_id),
            FOREIGN KEY (poll_id) REFERENCES polls(id) ON DELETE CASCADE,
            FOREIGN KEY (option_id) REFERENCES poll_options(id) ON DELETE CASCADE,
            FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE,
            INDEX idx_poll_votes_tally (poll_id, option_id)
        ) ENGINE=InnoDB"#,
        // A date picked on a form's date question: one row per date, so a
        // multi-date answer is several rows. Choice answers on a form go in
        // poll_votes like any other, since their option already says which
        // question they answer.
        //
        // The same rules as poll_votes, for the same reasons: user_id exists
        // only so the answer can be found to be replaced, nothing discloses
        // it, and there is no timestamp. No CHARSET clause either, so user_id
        // matches users.id's collation and the foreign key can be made.
        r#"CREATE TABLE IF NOT EXISTS poll_date_answers (
            poll_id BIGINT NOT NULL,
            question_id BIGINT NOT NULL,
            user_id VARCHAR(255) NOT NULL,
            answer_date DATE NOT NULL,
            PRIMARY KEY (question_id, user_id, answer_date),
            FOREIGN KEY (poll_id) REFERENCES polls(id) ON DELETE CASCADE,
            FOREIGN KEY (question_id) REFERENCES poll_questions(id) ON DELETE CASCADE,
            FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE,
            INDEX idx_poll_date_answers_voter (poll_id, user_id)
        ) ENGINE=InnoDB"#,
        // ------------------------------------------------------- chat prompt
        //
        // The pop-up the AI group chat shows each person once (see
        // routes/chat_prompt.rs). There is only ever one prompt, so the table
        // holds at most the row with id 1.
        //
        // `buttons` is a JSON array the route validates on the way in; TEXT
        // rather than JSON so it reads back as a plain string on MySQL too.
        // `version` goes up only when an admin asks for the prompt to be shown
        // again, so fixing a typo does not put it back in front of everyone.
        r#"CREATE TABLE IF NOT EXISTS chat_prompt (
            id TINYINT UNSIGNED PRIMARY KEY,
            enabled BOOLEAN NOT NULL DEFAULT FALSE,
            title VARCHAR(255) NOT NULL,
            body TEXT NOT NULL,
            buttons TEXT NOT NULL,
            version INT UNSIGNED NOT NULL DEFAULT 1,
            updated_at DATETIME(3) NOT NULL,
            updated_by VARCHAR(255) NOT NULL
        ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4"#,
        // The newest prompt version each account has been shown. One row per
        // account, replaced rather than appended to, and no timestamp: nothing
        // needs to know when someone opened the chat.
        r#"CREATE TABLE IF NOT EXISTS chat_prompt_seen (
            user_id VARCHAR(255) PRIMARY KEY,
            version INT UNSIGNED NOT NULL,
            FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
        ) ENGINE=InnoDB"#,
        // ------------------------------------------------------------- roles
        //
        // Roles-based access control (see crate::access). These replace the
        // `users.is_admin` switch, which is kept only so the one-time
        // migration in access::store::migrate can read it.
        //
        // `permission` holds a string crate::access::Permission produces; a
        // unit test pins those spellings. The admin role has no rows here: it
        // holds every permission implicitly.
        r#"CREATE TABLE IF NOT EXISTS roles (
            id BIGINT AUTO_INCREMENT PRIMARY KEY,
            name VARCHAR(64) NOT NULL UNIQUE,
            description VARCHAR(255) NOT NULL DEFAULT '',
            is_system BOOLEAN NOT NULL DEFAULT FALSE,
            created_at DATETIME(3) NOT NULL DEFAULT CURRENT_TIMESTAMP(3)
        ) ENGINE=InnoDB"#,
        r#"CREATE TABLE IF NOT EXISTS role_permissions (
            role_id BIGINT NOT NULL,
            permission VARCHAR(64) NOT NULL,
            PRIMARY KEY (role_id, permission),
            FOREIGN KEY (role_id) REFERENCES roles(id) ON DELETE CASCADE
        ) ENGINE=InnoDB"#,
        r#"CREATE TABLE IF NOT EXISTS user_roles (
            user_id VARCHAR(255) NOT NULL,
            role_id BIGINT NOT NULL,
            granted_at DATETIME(3) NOT NULL DEFAULT CURRENT_TIMESTAMP(3),
            granted_by VARCHAR(255) NULL,
            PRIMARY KEY (user_id, role_id),
            INDEX idx_user_roles_role (role_id),
            FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE,
            FOREIGN KEY (role_id) REFERENCES roles(id) ON DELETE CASCADE
        ) ENGINE=InnoDB"#,
        // Every change to who can do what. Usernames, not foreign keys, so
        // the trail outlives the accounts in it.
        r#"CREATE TABLE IF NOT EXISTS access_audit (
            id BIGINT AUTO_INCREMENT PRIMARY KEY,
            at DATETIME(3) NOT NULL,
            actor VARCHAR(255) NOT NULL,
            action VARCHAR(32) NOT NULL,
            target VARCHAR(255) NOT NULL,
            detail TEXT NULL,
            INDEX idx_access_audit_at (at)
        ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4"#,
        // ------------------------------------------------------- email links
        //
        // Single-use links sent by email (see crate::email): confirming an
        // address (`verify`) and resetting a password (`reset`).
        //
        // Only the SHA-256 of a token is stored. `email` is the address the
        // link went to: for `verify` it is the address being confirmed, which
        // is not written to `users.email` until the link is used; for `reset`
        // the link stops working if the account's address changes after it
        // was sent. Times are UTC and only ever compared in SQL.
        //
        // Used links are deleted. Expired ones are kept for a day, because the
        // per-account send limits count them.
        r#"CREATE TABLE IF NOT EXISTS email_tokens (
            id BIGINT AUTO_INCREMENT PRIMARY KEY,
            user_id VARCHAR(255) NOT NULL,
            purpose VARCHAR(16) NOT NULL,
            token_hash CHAR(64) NOT NULL UNIQUE,
            email VARCHAR(255) NOT NULL,
            created_at DATETIME NOT NULL,
            expires_at DATETIME NOT NULL,
            INDEX idx_email_tokens_user (user_id, purpose, created_at),
            FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
        ) ENGINE=InnoDB"#,
        // --------------------------------------------------------------- mcp
        //
        // Personal access tokens for the MCP endpoint (see crate::mcp). As
        // with email links, only the SHA-256 of a token is stored; `hint` is
        // its first few characters, so the owner can tell tokens apart.
        //
        // `permissions` is the comma-separated list the token was issued
        // for. It is a ceiling, not a grant: every request intersects it with
        // what the account holds at that moment. `session_version` ties the
        // token to the account's sessions, so a password change or "Sign out
        // everywhere" ends it too. Times are UTC and only compared in SQL.
        //
        // No charset clause, like email_tokens: the foreign key needs
        // `user_id` to match `users.id`, which takes the server default.
        r#"CREATE TABLE IF NOT EXISTS mcp_tokens (
            id BIGINT AUTO_INCREMENT PRIMARY KEY,
            user_id VARCHAR(255) NOT NULL,
            name VARCHAR(64) NOT NULL,
            token_hash CHAR(64) NOT NULL UNIQUE,
            hint VARCHAR(16) NOT NULL,
            permissions TEXT NOT NULL,
            session_version INT UNSIGNED NOT NULL,
            created_at DATETIME(3) NOT NULL,
            expires_at DATETIME(3) NOT NULL,
            last_used_at DATETIME(3) NULL,
            INDEX idx_mcp_tokens_user (user_id),
            FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
        ) ENGINE=InnoDB"#,
        // Every tool an assistant called, by whom and with which token.
        // Written before the tool runs, then given its outcome, the way
        // console_audit is. No foreign keys, for the same reason: the record
        // outlives the token and the account.
        r#"CREATE TABLE IF NOT EXISTS mcp_audit (
            id BIGINT AUTO_INCREMENT PRIMARY KEY,
            at DATETIME(3) NOT NULL,
            username VARCHAR(255) NOT NULL,
            token_id BIGINT NOT NULL,
            token_name VARCHAR(64) NOT NULL,
            tool VARCHAR(64) NOT NULL,
            arguments TEXT NULL,
            outcome VARCHAR(16) NOT NULL,
            detail TEXT NULL,
            INDEX idx_mcp_audit_at (at),
            INDEX idx_mcp_audit_user (username, id)
        ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4"#,
    ];

    for create_table in &tables {
        log::info!("Running: {}", &create_table[..create_table.len().min(60)]);
        sqlx::query(create_table).execute(pool).await?;
        log::info!("OK");
    }

    log::info!("Database tables created/verified successfully");
    Ok(())
}

async fn create_api_keys_table(pool: &MySqlPool) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"CREATE TABLE IF NOT EXISTS api_keys (
            id VARCHAR(36) PRIMARY KEY,
            name VARCHAR(100) NOT NULL,
            api_key VARCHAR(64) NOT NULL UNIQUE,
            hourly_limit INT NOT NULL DEFAULT 100,
            created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
            last_reset TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
            request_count INT DEFAULT 0
        )"#,
    )
    .execute(pool)
    .await?;
    log::info!("API keys table created/verified successfully");
    Ok(())
}

/// Brings a polls schema from before forms existed up to date.
///
/// `CREATE TABLE IF NOT EXISTS` does nothing to a table that is already there,
/// so the two columns forms added reach older installs here. Both checks read
/// INFORMATION_SCHEMA first, so running this again is a no-op.
///
/// Runs after setup_database, which has by then created poll_questions -- the
/// table the new foreign key on poll_options points at.
async fn migrate_polls(pool: &MySqlPool) -> Result<(), sqlx::Error> {
    let columns: Vec<(String, String)> = sqlx::query_as(
        r#"SELECT TABLE_NAME, COLUMN_NAME FROM INFORMATION_SCHEMA.COLUMNS
           WHERE TABLE_SCHEMA = DATABASE()
           AND TABLE_NAME IN ('polls', 'poll_options')"#,
    )
    .fetch_all(pool)
    .await?;
    let has = |table: &str, column: &str| {
        columns
            .iter()
            .any(|(t, c)| t.eq_ignore_ascii_case(table) && c.eq_ignore_ascii_case(column))
    };

    // Every poll that exists already asks one question, so 'poll' is what
    // each of them is.
    if !has("polls", "kind") {
        log::info!("Adding polls.kind column...");
        sqlx::query("ALTER TABLE polls ADD COLUMN kind VARCHAR(16) NOT NULL DEFAULT 'poll'")
            .execute(pool)
            .await?;
        log::info!("Column polls.kind added successfully");
    }

    if !has("poll_options", "question_id") {
        log::info!("Adding poll_options.question_id column...");
        sqlx::query(
            "ALTER TABLE poll_options
               ADD COLUMN question_id BIGINT NULL AFTER poll_id,
               ADD CONSTRAINT fk_poll_options_question
                   FOREIGN KEY (question_id) REFERENCES poll_questions(id) ON DELETE CASCADE",
        )
        .execute(pool)
        .await?;
        log::info!("Column poll_options.question_id added successfully");
    }

    Ok(())
}

async fn fix_database_schema(pool: &MySqlPool) -> Result<(), sqlx::Error> {
    #[derive(sqlx::FromRow)]
    struct ColumnInfo {
        #[sqlx(rename = "COLUMN_NAME")]
        column_name: String,
        #[sqlx(rename = "COLUMN_DEFAULT")]
        column_default: Option<String>,
        #[sqlx(rename = "IS_NULLABLE")]
        is_nullable: String,
    }

    let columns: Vec<ColumnInfo> = sqlx::query_as(
        r#"SELECT COLUMN_NAME, COLUMN_DEFAULT, IS_NULLABLE
           FROM INFORMATION_SCHEMA.COLUMNS
           WHERE TABLE_SCHEMA = DATABASE()
           AND TABLE_NAME = 'users'"#,
    )
    .fetch_all(pool)
    .await?;

    let column_names: Vec<&str> = columns.iter().map(|c| c.column_name.as_str()).collect();
    log::info!("Current users table columns: {:?}", column_names);

    // Rename password -> password_hash if needed
    if column_names.contains(&"password") && !column_names.contains(&"password_hash") {
        log::info!("Renaming password column to password_hash...");
        sqlx::query("ALTER TABLE users CHANGE password password_hash VARCHAR(255) NOT NULL")
            .execute(pool)
            .await?;
        log::info!("Column renamed successfully");
    }

    // Rename isAdmin -> is_admin if needed
    if column_names.contains(&"isAdmin") && !column_names.contains(&"is_admin") {
        log::info!("Renaming isAdmin column to is_admin...");
        sqlx::query("ALTER TABLE users CHANGE isAdmin is_admin BOOLEAN DEFAULT FALSE")
            .execute(pool)
            .await?;
        log::info!("Column renamed successfully");
    }

    // Rename is_plexallowed -> is_chatallowed. The Plex flag was never used,
    // so it was repurposed to gate the AI group chat (ai_gc_app) rather than
    // adding a column next to it.
    if column_names.contains(&"is_plexallowed") && !column_names.contains(&"is_chatallowed") {
        log::info!("Renaming is_plexallowed column to is_chatallowed...");
        sqlx::query("ALTER TABLE users CHANGE is_plexallowed is_chatallowed BOOLEAN DEFAULT FALSE")
            .execute(pool)
            .await?;
        log::info!("Column renamed successfully");
    }

    // Fix created_at default
    if let Some(col) = columns.iter().find(|c| c.column_name == "created_at") {
        if col.column_default.is_none() && col.is_nullable == "NO" {
            log::info!("Fixing created_at column to have default value...");
            sqlx::query(
                "ALTER TABLE users MODIFY created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP",
            )
            .execute(pool)
            .await?;
            log::info!("created_at column fixed successfully");
        }
    }

    // Add is_member if missing
    if !column_names.contains(&"is_member") {
        log::info!("Adding is_member column...");
        sqlx::query("ALTER TABLE users ADD is_member BOOLEAN DEFAULT FALSE")
            .execute(pool)
            .await?;
        log::info!("Column is_member added successfully");
    }

    // Add is_og column if missing
    if !column_names.contains(&"is_og") {
        log::info!("Adding is_og column...");
        sqlx::query("ALTER TABLE users ADD is_og BOOLEAN DEFAULT FALSE")
            .execute(pool)
            .await?;
        log::info!("Column is_og added successfully");
    }

    // Add email column if missing (used by Google OAuth + auto-link)
    if !column_names.contains(&"email") {
        log::info!("Adding email column...");
        sqlx::query("ALTER TABLE users ADD email VARCHAR(255) NULL")
            .execute(pool)
            .await?;
        log::info!("Column email added successfully");
    }

    // Add oauth_provider column if missing
    if !column_names.contains(&"oauth_provider") {
        log::info!("Adding oauth_provider column...");
        sqlx::query("ALTER TABLE users ADD oauth_provider VARCHAR(50) NULL")
            .execute(pool)
            .await?;
        log::info!("Column oauth_provider added successfully");
    }

    // Add oauth_subject column if missing
    if !column_names.contains(&"oauth_subject") {
        log::info!("Adding oauth_subject column...");
        sqlx::query("ALTER TABLE users ADD oauth_subject VARCHAR(255) NULL")
            .execute(pool)
            .await?;
        log::info!("Column oauth_subject added successfully");
    }

    // Whether `email` has been proven to belong to the account holder: by a
    // link sent to it, or by Google saying so. Only a verified address is
    // used for password resets or to link a Google sign-in, because an
    // unverified one is just something somebody typed.
    //
    // Existing rows start unverified. The only addresses stored before this
    // column came from Google sign-ups, and those are confirmed the next time
    // the account signs in with Google (see oauth_google::callback).
    if !column_names.contains(&"email_verified") {
        log::info!("Adding email_verified column...");
        sqlx::query("ALTER TABLE users ADD email_verified BOOLEAN NOT NULL DEFAULT FALSE")
            .execute(pool)
            .await?;
        log::info!("Column email_verified added successfully");
    }

    // Bumped to end every session the account has (password changed or reset,
    // "Sign out everywhere"). Each session token carries the version it was
    // issued under and stops working once they differ; see
    // middleware::auth::authenticate. Existing tokens carry none, which reads
    // as 0, so adding the column signs nobody out.
    if !column_names.contains(&"session_version") {
        log::info!("Adding session_version column...");
        sqlx::query("ALTER TABLE users ADD session_version INT UNSIGNED NOT NULL DEFAULT 0")
            .execute(pool)
            .await?;
        log::info!("Column session_version added successfully");
    }

    // Add unique indexes if missing. Check INFORMATION_SCHEMA.STATISTICS;
    // MariaDB allows multiple NULLs in a unique index, which is what we want
    // because existing rows have NULL email / oauth_subject.
    let index_names: Vec<(String,)> = sqlx::query_as(
        r#"SELECT DISTINCT INDEX_NAME FROM INFORMATION_SCHEMA.STATISTICS
           WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = 'users'"#,
    )
    .fetch_all(pool)
    .await?;
    let index_names: Vec<&str> = index_names.iter().map(|(n,)| n.as_str()).collect();

    if !index_names.contains(&"idx_users_email") {
        log::info!("Adding unique index idx_users_email...");
        sqlx::query("CREATE UNIQUE INDEX idx_users_email ON users (email)")
            .execute(pool)
            .await?;
        log::info!("Index idx_users_email added successfully");
    }

    if !index_names.contains(&"idx_users_oauth") {
        log::info!("Adding unique index idx_users_oauth...");
        sqlx::query("CREATE UNIQUE INDEX idx_users_oauth ON users (oauth_provider, oauth_subject)")
            .execute(pool)
            .await?;
        log::info!("Index idx_users_oauth added successfully");
    }

    Ok(())
}

async fn seed_components(pool: &MySqlPool) -> Result<(), sqlx::Error> {
    let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM components")
        .fetch_one(pool)
        .await?;

    if count.0 == 0 {
        let now = chrono::Utc::now()
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        let seeds = vec![
            ("login", "Login"),
            ("developer-login", "Developer Login"),
            ("public-api", "Public API"),
            ("minecraft-server", "Minecraft Server"),
            ("storage", "Storage"),
            ("private-api", "Private API"),
        ];

        for (id, name) in seeds {
            sqlx::query(
                "INSERT INTO components (id, name, status, last_updated) VALUES (?, ?, 'operational', ?)",
            )
            .bind(id)
            .bind(name)
            .bind(&now)
            .execute(pool)
            .await?;
        }
        log::info!("Seeded database with initial components");
    } else {
        log::info!("Components already exist, skipping seeding");
    }

    Ok(())
}

async fn seed_history_wiki(pool: &MySqlPool) -> Result<(), sqlx::Error> {
    let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM history_wiki")
        .fetch_one(pool)
        .await?;

    if count.0 == 0 {
        sqlx::query(
            "INSERT INTO history_wiki (slug, content) VALUES (?, ?)",
        )
        .bind("main")
        .bind("Welcome to the wiki!")
        .execute(pool)
        .await?;
        log::info!("Seeded database with initial history wiki page");
    } else {
        log::info!("History wiki page already exists, skipping seeding");
    }

    Ok(())
}
