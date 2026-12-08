//! What the hidden-column check adds to an AI connect, on the stress datasets. Ignored; run by
//! hand with DBENTO_PG_17_STRESS_URL and DBENTO_STRESS_SQLITE set. Prints only.
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::{Duration, Instant};

use dbento_core::{AiLogin, Secret, SessionOptions, Workspace, connect};

const RUNS: usize = 20;
const TEN: &str = "'public.wide.t2', 'public.wide.t3', 'public.wide.t4', 'public.wide.t5', 'public.wide.t6', 'public.wide.n2', 'public.wide.n3', 'public.wide.n4', 'public.wide.n5', 'public.big.h'";

fn report(label: &str, mut times: Vec<Duration>) {
    times.sort();
    eprintln!(
        "{label}: min {:?} median {:?} max {:?} over {RUNS}",
        times[0],
        times[RUNS / 2],
        times[RUNS - 1]
    );
}

async fn timed(
    ws: &Workspace,
    secret: Option<Secret>,
    ai: Option<Option<Secret>>,
) -> Vec<Duration> {
    let conn = ws.declared("c").unwrap();
    let mut out = Vec::new();
    for _ in 0..RUNS {
        let mut opts = SessionOptions::default();
        opts.ai = ai.clone().map(AiLogin::new);
        let start = Instant::now();
        let s = connect(ws, conn, secret.clone(), opts).await.unwrap();
        out.push(start.elapsed());
        s.close().await.unwrap();
    }
    out
}

fn workspace(body: &str) -> Workspace {
    let text = format!("dbento = 1\n{body}");
    Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), &text).unwrap()
}

#[tokio::test]
#[ignore = "measures the stress datasets; run by hand"]
async fn hidden_column_check_cost_on_postgres() {
    let Ok(url) = std::env::var("DBENTO_PG_17_STRESS_URL") else {
        eprintln!("DBENTO_PG_17_STRESS_URL is not set; skipped");
        return;
    };
    let config = tokio_postgres::Config::from_str(&url).unwrap();
    let host = match config.get_hosts().first() {
        Some(tokio_postgres::config::Host::Tcp(h)) => h.clone(),
        other => panic!("needs a TCP host, got {other:?}"),
    };
    let port = config.get_ports().first().copied().unwrap_or(5432);
    let user = config.get_user().unwrap().to_owned();
    let password = String::from_utf8(config.get_password().unwrap().to_vec()).unwrap();
    let database = config.get_dbname().unwrap().to_owned();
    let (admin, connection) = config.connect(tokio_postgres::NoTls).await.unwrap();
    tokio::spawn(connection);
    let login = format!("aicost_{}", std::process::id());
    admin
        .batch_execute(&format!(
            "CREATE ROLE {login} LOGIN PASSWORD '{password}'; GRANT USAGE ON SCHEMA public TO {login};
             GRANT SELECT (id, t1, n1) ON wide TO {login}; GRANT SELECT (id) ON big TO {login}"
        ))
        .await
        .unwrap();
    let main = Some(Secret::new(password.clone()));
    let ai = Some(Some(Secret::new(password.clone())));
    let base = format!(
        "[connections.c]\nengine = \"postgres\"\nhost = \"{host}\"\nport = {port}\ndatabase = \"{database}\"\nuser = \"{user}\"\n[connections.c.ai]\nuser = \"{login}\"\n"
    );
    report(
        "pg user session",
        timed(&workspace(&base), main.clone(), None).await,
    );
    report(
        "pg ai login, no hidden",
        timed(&workspace(&base), main.clone(), ai.clone()).await,
    );
    let one = workspace(&format!("{base}hidden = ['public.wide.t2']\n"));
    report(
        "pg ai, 1 hidden",
        timed(&one, main.clone(), ai.clone()).await,
    );
    let ten = workspace(&format!("{base}hidden = [{TEN}]\n"));
    report("pg ai, 10 hidden", timed(&ten, main, ai).await);
    admin
        .batch_execute(&format!("DROP OWNED BY {login}; DROP ROLE {login}"))
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "measures the stress datasets; run by hand"]
async fn hidden_column_check_cost_on_sqlite() {
    let Ok(path) = std::env::var("DBENTO_STRESS_SQLITE") else {
        eprintln!("DBENTO_STRESS_SQLITE is not set; skipped");
        return;
    };
    let base = format!("[connections.c]\nengine = \"sqlite\"\npath = '{path}'\nread_only = true\n");
    report(
        "sqlite user session",
        timed(&workspace(&base), None, None).await,
    );
    let one = workspace(&format!("{base}[connections.c.ai]\nhidden = ['wide.t2']\n"));
    report("sqlite ai, 1 hidden", timed(&one, None, Some(None)).await);
    let ten = workspace(&format!(
        "{base}[connections.c.ai]\nhidden = [{}]\n",
        TEN.replace("public.", "")
    ));
    report("sqlite ai, 10 hidden", timed(&ten, None, Some(None)).await);
}
