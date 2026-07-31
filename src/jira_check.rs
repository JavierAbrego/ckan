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
        Some(key) => cfg
            .mappings
            .iter()
            .filter(|m| m.jira_project.eq_ignore_ascii_case(key))
            .collect(),
        None => cfg.mappings.iter().collect(),
    };

    if targets.is_empty() {
        match only {
            Some(key) => {
                eprintln!(
                    "ckan: no [[mapping]] block for project {} in {}. Add one with jira_project and repo, \
or run without arguments to check every mapped project.",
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
