//! El flag `--jira-check`: diagnostico de la conexion con Jira.
//!
//! Lee la configuracion real, llama a la API real e imprime lo que encuentra.
//! NO abre la TUI ni necesita tmux, para poder depurar credenciales desde
//! cualquier shell. Es permanente: cuando algo falle en el orquestador, este
//! es el sitio donde se comprueba si el problema son las credenciales.
//!
//! Aqui se tolera el fallo de un proyecto y se sigue con el siguiente. Es la
//! excepcion consciente a que `list_stories` propague su error: abortar en el
//! primer proyecto roto haria inutil una herramienta de diagnostico, porque
//! esconderia el estado de todos los demas.

use crate::config::{self, Config, ConfigError};
use crate::jira::JiraClient;
use std::path::Path;

/// Codigos de salida. `--jira-check` es un comando de shell, asi que su valor
/// de retorno tiene que poder encadenarse en un script.
const EXIT_OK: i32 = 0;
const EXIT_FAILED: i32 = 1;

/// Ejecuta el diagnostico. `only` acota a un unico proyecto.
/// Devuelve el codigo de salida del proceso.
pub fn run(only: Option<&str>) -> i32 {
    let cfg = match config::load() {
        Ok(c) => c,
        Err(e) => {
            // Los cuatro casos (ausente, ilegible, mal formado, clave que
            // falta) ya llevan en su Display la ruta y que hacer.
            eprintln!("ckan: {}", e);
            if matches!(e, ConfigError::Missing { .. }) {
                print_example();
            }
            return EXIT_FAILED;
        }
    };

    warn_on_permissions(&cfg);

    println!("site:  {}", cfg.jira.url);
    // El email se muestra porque es la mitad de la credencial que el usuario
    // necesita ver para saber que cuenta esta usando. El token NUNCA: no se
    // imprime ni entero ni parcial, ni siquiera su longitud.
    println!("user:  {}", cfg.jira.email);

    let client = JiraClient::new(&cfg.jira);

    // Primero autenticar, y abortar si falla. No es un paso ceremonial: una
    // busqueda con token invalido devuelve 200 y cero issues (ver MYSELF_PATH
    // en jira.rs), asi que sin esto un token caducado se leeria como "no hay
    // stories" y mandaria al usuario a buscar el fallo donde no esta.
    match client.verify_credentials() {
        Ok(acct) => {
            let who = acct
                .display_name
                .or(acct.email)
                .unwrap_or_else(|| "unknown account".into());
            println!("auth:  ok, authenticated as {}", who);
        }
        Err(e) => {
            eprintln!("ckan: {}", e);
            return EXIT_FAILED;
        }
    }

    let targets: Vec<&config::Mapping> = match only {
        Some(key) => select(&cfg, &client, key),
        None => cfg.mappings.iter().collect(),
    };

    if targets.is_empty() {
        match only {
            Some(key) => {
                eprintln!(
                    "ckan: no [[mapping]] block matches project {} in {}, by configured name or by real key. \
Add one with jira_project and repo, or run without arguments to check every mapped project.",
                    key,
                    cfg.path.display()
                );
            }
            None => {
                eprintln!(
                    "ckan: {} has no [[mapping]] blocks. Add one per project with jira_project and repo.",
                    cfg.path.display()
                );
            }
        }
        return EXIT_FAILED;
    }

    let mut failed = 0usize;

    for m in targets {
        println!();
        println!("project {}  ->  {}", m.jira_project, m.repo);

        // La mitad local del mapeo se revisa siempre, pase lo que pase con
        // Jira: son dos fallos independientes y el usuario quiere ver los dos
        // en una sola pasada, no arreglar uno para descubrir el otro.
        if !check_repo(&m.repo) {
            failed += 1;
        }

        // Resolver el proyecto ANTES de listar. Una busqueda sobre una clave
        // inexistente devuelve 200 y cero issues (ver PROJECT_SEARCH_PATH en
        // jira.rs), asi que sin esto una errata en el config.toml se imprimiria
        // como "0 stories" con exito y el usuario buscaria el fallo donde no
        // esta. De paso se muestra la clave real, que puede no ser lo que hay
        // en el fichero: el usuario mapea nombres y Jira los resuelve.
        match client.resolve_project(&m.jira_project) {
            Ok(p) => match p.name.as_deref() {
                Some(name) if !name.eq_ignore_ascii_case(&m.jira_project) => {
                    println!("  resolved to {} ({})", p.key, name);
                }
                _ if !p.key.eq_ignore_ascii_case(&m.jira_project) => {
                    println!("  resolved to {}", p.key);
                }
                _ => {}
            },
            Err(e) => {
                eprintln!("  failed: {}", e);
                failed += 1;
                continue;
            }
        }

        match client.list_stories(&m.jira_project) {
            Ok(stories) if stories.is_empty() => {
                // Un proyecto vacio es un resultado valido, no un fallo: no
                // cuenta para el codigo de salida.
                println!("  0 stories");
            }
            Ok(stories) => {
                println!("  {}", count(stories.len()));
                for s in &stories {
                    println!("  {:<12} [{}] {}", s.key, s.status, s.summary);
                    print_transitions(&client, &s.key);
                }
            }
            Err(e) => {
                // Seguimos con el siguiente proyecto a proposito.
                eprintln!("  failed: {}", e);
                failed += 1;
            }
        }
    }

    if failed > 0 {
        EXIT_FAILED
    } else {
        EXIT_OK
    }
}

/// Imprime los estados a los que la story puede moverse ahora mismo.
///
/// SOLO LECTURA, y es la propiedad importante de esta funcion: llama a
/// `available_transitions` (un GET) y NUNCA a `transition_to_first_of`. `--jira-check`
/// es un diagnostico; ejecutarlo dos veces tiene que dejar Jira igual que
/// estaba, asi que ninguna ruta de aqui escribe.
///
/// El dato importa porque el workflow difiere entre proyectos: RM no tiene
/// `Blocked` y VT si. Sin verlo, un salto que falla parece una errata.
///
/// Cuesta un GET extra por story. Aceptable: esto se invoca a mano cuando algo
/// ya ha fallado, no en un bucle.
///
/// Un fallo aqui NO cuenta para el codigo de salida ni corta el listado: la
/// story se ha listado bien y ese es el diagnostico principal. Que las
/// transiciones no se puedan leer es informacion de menos, no un mapeo roto.
fn print_transitions(client: &JiraClient, key: &str) {
    match client.available_transitions(key) {
        Ok(ts) if ts.is_empty() => {
            println!("  {:<12} -> (no transitions available)", "");
        }
        Ok(ts) => {
            let dests: Vec<&str> = ts.iter().map(|t| t.to.as_str()).collect();
            println!("  {:<12} -> {}", "", dests.join(", "));
        }
        Err(e) => {
            eprintln!("  {:<12} -> transitions unavailable: {}", "", e);
        }
    }
}

/// Elige los mapeos que casan con lo que el usuario escribio.
///
/// Acepta las DOS formas de nombrar un proyecto, porque las dos aparecen en la
/// pantalla: el valor de `jira_project` del fichero (`revolucionmusic`) y la
/// clave real que este mismo comando imprime como `resolved to RM`. Un usuario
/// que ve `RM` en la salida teclea `RM`, y rechazarselo mandandole a anadir un
/// `[[mapping]]` que ya existe es el peor consejo posible.
///
/// La comparacion por cadena cruda va primero porque no cuesta red. Solo si no
/// encuentra nada se resuelven los proyectos contra Jira para comparar por
/// clave real; el fallo de resolver uno no aborta la busqueda, que para eso
/// esto es un diagnostico.
fn select<'a>(cfg: &'a Config, client: &JiraClient, key: &str) -> Vec<&'a config::Mapping> {
    let raw: Vec<&config::Mapping> = cfg
        .mappings
        .iter()
        .filter(|m| m.jira_project.eq_ignore_ascii_case(key))
        .collect();
    if !raw.is_empty() {
        return raw;
    }

    cfg.mappings
        .iter()
        .filter(|m| match client.resolve_project(&m.jira_project) {
            Ok(p) => p.key.eq_ignore_ascii_case(key),
            Err(_) => false,
        })
        .collect()
}

/// Comprueba la mitad LOCAL del mapeo: que el repo existe y es un repo de git.
///
/// El mapeo tiene dos mitades y hasta ahora el diagnostico solo revisaba la de
/// Jira. Un repo que no esta es un mapeo roto igual que un proyecto que no
/// existe: quien vaya a crear el worktree fallara, y este es el sitio donde eso
/// tiene que salir. Devuelve `false` si el mapeo esta roto.
fn check_repo(repo: &str) -> bool {
    let path = Path::new(repo);
    if !path.exists() {
        eprintln!(
            "  failed: repo path not found: {}. Fix the repo path in this [[mapping]] block.",
            repo
        );
        return false;
    }
    // `.git` es un directorio en un clon normal y un FICHERO en un worktree,
    // asi que se comprueba la existencia, no que sea un directorio: ckan crea
    // worktrees, y rechazarlos aqui seria rechazar su propio resultado.
    if !path.join(".git").exists() {
        eprintln!(
            "  failed: {} is not a git repository (no .git). Point the repo path at a git clone.",
            repo
        );
        return false;
    }
    true
}

/// "1 story" / "3 stories". Un "1 stories" en la salida de una herramienta de
/// diagnostico resta credibilidad a todo lo demas que imprime.
fn count(n: usize) -> String {
    if n == 1 {
        "1 story".to_string()
    } else {
        format!("{} stories", n)
    }
}

/// Aviso de permisos laxos. Este es el UNICO sitio donde se da: al arrancar la
/// TUI seria un warning recurrente que se aprende a ignorar, y obligaria a
/// meter un canal de UI dentro de `config.rs`.
#[cfg(unix)]
fn warn_on_permissions(cfg: &Config) {
    if config::is_world_or_group_readable(&cfg.path) {
        eprintln!(
            "ckan: warning: {} holds an API token and is readable by other users. \
Restrict it with: chmod 600 {}",
            cfg.path.display(),
            cfg.path.display()
        );
    }
}

#[cfg(not(unix))]
fn warn_on_permissions(_cfg: &Config) {}

/// Plantilla del fichero que falta. Se imprime solo cuando no existe, que es
/// justo cuando el usuario no sabe que escribir ni donde.
fn print_example() {
    eprintln!();
    eprintln!("Expected file: {}", config::config_path().display());
    eprintln!();
    eprintln!("[jira]");
    eprintln!("url = \"https://your-site.atlassian.net\"");
    eprintln!("email = \"you@example.com\"");
    eprintln!("token = \"your-atlassian-api-token\"");
    eprintln!();
    eprintln!("[[mapping]]");
    eprintln!("jira_project = \"YOURPROJECT\"");
    eprintln!("repo = \"/path/to/the/repo\"");
    eprintln!();
    eprintln!("Create the API token at https://id.atlassian.com/manage-profile/security/api-tokens");
    eprintln!("Then restrict the file: chmod 600 {}", config::config_path().display());
}
