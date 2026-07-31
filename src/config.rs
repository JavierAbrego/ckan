//! Configuracion de usuario: credenciales de Jira y mapeo proyecto -> repo.
//!
//! Vive en `~/.config/ckan/config.toml` y se parsea A MANO, sin la crate
//! `toml`. Cuatro claves no justifican arrastrar un arbol de dependencias, y
//! hay precedente en `store.rs`, que resuelve XDG sin `dirs`.
//!
//! El contrato del parser es deliberadamente estrecho y tolerante:
//!   - Se ignoran EN SILENCIO las secciones desconocidas, las claves
//!     desconocidas dentro de una seccion conocida, las lineas en blanco y los
//!     comentarios (`#`).
//!   - Solo es error fatal lo que impide operar: que falte `[jira].url`,
//!     `[jira].email` o `[jira].token`, o un `[[mapping]]` sin `jira_project`
//!     o sin `repo`.
//!   - Se aceptan pares `clave = "valor"` con espacios opcionales alrededor
//!     del `=` (el fichero real mezcla `url= "..."` y `email="..."`).
//!   - NO se soportan comillas simples, strings multilinea, valores no-string
//!     ni arrays inline: se tratan como valor ausente y, si caen en una clave
//!     obligatoria, se reporta fichero mal formado con el numero de linea.
//!
//! Este modulo NO habla con la red: solo lee disco y entorno. Quien hace HTTP
//! es `jira.rs`.

use std::fmt;
use std::path::{Path, PathBuf};

/// Ruta relativa del fichero dentro del directorio de configuracion. Aislada
/// aqui porque es el contrato con el usuario: si cambia, hay que cambiarla en
/// un solo sitio y actualizar los mensajes de error que la citan.
const CONFIG_NAME: &str = "ckan/config.toml";

/// Variables de entorno que pisan las claves del fichero. Sirven para probar
/// credenciales sin tocar el disco (y para inyectar un token corrupto al
/// verificar el manejo de errores).
const ENV_URL: &str = "CKAN_JIRA_URL";
const ENV_EMAIL: &str = "CKAN_JIRA_EMAIL";
const ENV_TOKEN: &str = "CKAN_JIRA_TOKEN";

/// Un valor que nunca debe acabar en un log, un mensaje de error ni un fichero
/// de estado.
///
/// La proteccion es de TIPO, no de disciplina: el `Debug` manual imprime
/// `<redacted>`, asi que ni un `{:?}` despistado sobre la config entera ni un
/// `dbg!` filtran el token. Para leerlo hay que pedirlo explicitamente con
/// `expose()`, y ese nombre es la senal de alarma en el review.
///
/// Tampoco implementamos `Display`, para que no se pueda interpolar sin querer
/// con `{}`.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(s: impl Into<String>) -> Secret {
        Secret(s.into())
    }

    /// Unico camino al valor en claro. Llamalo solo donde el secreto tiene que
    /// viajar de verdad (la cabecera de autenticacion), nunca para mostrarlo.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

/// Credenciales de Jira Cloud.
///
/// Sin `Serialize` a proposito (ver el doc del modulo): lo que no se puede
/// serializar no se puede filtrar a `board.json` ni a ningun otro volcado.
#[derive(Debug, Clone)]
pub struct JiraConfig {
    /// Base del sitio, sin barra final (`https://algo.atlassian.net`).
    pub url: String,
    pub email: String,
    pub token: Secret,
}

/// Una entrada `[[mapping]]`: que proyecto de Jira corresponde a que repo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mapping {
    pub jira_project: String,
    pub repo: String,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub jira: JiraConfig,
    pub mappings: Vec<Mapping>,
    /// De donde se leyo, para poder citarla en avisos y errores.
    pub path: PathBuf,
}

#[derive(Debug)]
pub enum ConfigError {
    /// No hay fichero. Es el caso del primer arranque, no una anomalia.
    Missing { path: PathBuf },
    /// El fichero esta pero no se puede leer (permisos, es un directorio...).
    Unreadable { path: PathBuf, source: String },
    /// Sintaxis que no sabemos interpretar en una clave que necesitamos.
    Malformed {
        path: PathBuf,
        line: usize,
        reason: String,
    },
    /// Falta una clave sin la que no se puede operar.
    MissingKey { path: PathBuf, key: String },
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::Missing { path } => write!(
                f,
                "no config file at {}. Create it with a [jira] section holding url, email and token, \
and one [[mapping]] block per project with jira_project and repo.",
                path.display()
            ),
            ConfigError::Unreadable { path, source } => write!(
                f,
                "cannot read {}: {}. Check that the file exists and that you own it.",
                path.display(),
                source
            ),
            ConfigError::Malformed { path, line, reason } => write!(
                f,
                "{}:{}: {}. Write the value as key = \"value\" with double quotes on a single line.",
                path.display(),
                line,
                reason
            ),
            ConfigError::MissingKey { path, key } => write!(
                f,
                "{} is missing {}. Add it and run again.",
                path.display(),
                key
            ),
        }
    }
}

/// Directorio de configuracion segun XDG. Mismo criterio que `store.rs` usa
/// para el estado, pero con `XDG_CONFIG_HOME` y su fallback `~/.config`.
fn config_dir() -> PathBuf {
    if let Ok(x) = std::env::var("XDG_CONFIG_HOME") {
        if !x.is_empty() {
            return PathBuf::from(x);
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    let mut p = PathBuf::from(home);
    p.push(".config");
    p
}

/// Ruta esperada del fichero de configuracion.
pub fn config_path() -> PathBuf {
    config_dir().join(CONFIG_NAME)
}

/// Lee y valida la configuracion del sitio habitual.
pub fn load() -> Result<Config, ConfigError> {
    load_from(&config_path())
}

/// Igual que `load`, pero contra una ruta concreta. Es lo que ejercitan los
/// tests, para no depender del `$HOME` de quien los ejecute.
pub fn load_from(path: &Path) -> Result<Config, ConfigError> {
    let raw = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(ConfigError::Missing {
                path: path.to_path_buf(),
            })
        }
        Err(e) => {
            return Err(ConfigError::Unreadable {
                path: path.to_path_buf(),
                source: e.to_string(),
            })
        }
    };
    parse(&raw, path)
}

/// Una clave leida del fichero, con la linea donde aparecio para poder
/// senalarla si resulta estar mal escrita.
struct Entry {
    value: Option<String>,
    line: usize,
}

/// Estado del recorrido: en que bloque estamos cayendo.
enum Section {
    /// `[jira]`.
    Jira,
    /// Un `[[mapping]]` en curso.
    Mapping,
    /// Cualquier otra seccion: la ignoramos entera.
    Other,
    /// Antes de la primera cabecera.
    None,
}

/// Un `[[mapping]]` a medio leer.
struct Pending {
    /// Linea de la cabecera `[[mapping]]`, para senalar el bloque si le falta
    /// alguna clave.
    header_line: usize,
    project: Option<Entry>,
    repo: Option<Entry>,
}

impl Pending {
    fn new(header_line: usize) -> Pending {
        Pending {
            header_line,
            project: None,
            repo: None,
        }
    }

    /// Valida y cierra el bloque. Un mapeo a medias es error fatal: apuntaria
    /// trabajo al repo equivocado, y eso es peor que no arrancar.
    fn finish(self, path: &Path) -> Result<Mapping, ConfigError> {
        Ok(Mapping {
            jira_project: value_of(&self.project, "jira_project", path, self.header_line)?,
            repo: value_of(&self.repo, "repo", path, self.header_line)?,
        })
    }
}

fn parse(raw: &str, path: &Path) -> Result<Config, ConfigError> {
    let mut section = Section::None;

    let mut url: Option<Entry> = None;
    let mut email: Option<Entry> = None;
    let mut token: Option<Entry> = None;

    // Cada `[[mapping]]` acumula en `pending` hasta que llega el siguiente
    // bloque o se acaba el fichero; entonces se valida y se vuelca aqui.
    let mut mappings: Vec<Mapping> = Vec::new();
    let mut pending: Option<Pending> = None;

    for (i, line) in raw.lines().enumerate() {
        let n = i + 1;
        let t = strip_comment(line).trim();
        if t.is_empty() {
            continue;
        }

        if let Some(header) = section_header(t) {
            // Cualquier cabecera cierra el `[[mapping]]` que estuviera abierto.
            if let Some(p) = pending.take() {
                mappings.push(p.finish(path)?);
            }
            section = match header {
                "[[mapping]]" => {
                    pending = Some(Pending::new(n));
                    Section::Mapping
                }
                "[jira]" => Section::Jira,
                _ => Section::Other,
            };
            continue;
        }

        let (key, value) = match split_pair(t) {
            Some(kv) => kv,
            // Linea que no es cabecera ni par clave/valor. La ignoramos: solo
            // nos importa si acaba faltando una clave obligatoria, y entonces
            // el error lo da la comprobacion de mas abajo.
            None => continue,
        };
        let entry = Entry { value, line: n };

        match section {
            Section::Jira => match key {
                "url" => url = Some(entry),
                "email" => email = Some(entry),
                "token" => token = Some(entry),
                _ => {}
            },
            Section::Mapping => {
                if let Some(p) = pending.as_mut() {
                    match key {
                        "jira_project" => p.project = Some(entry),
                        "repo" => p.repo = Some(entry),
                        _ => {}
                    }
                }
            }
            Section::Other | Section::None => {}
        }
    }

    if let Some(p) = pending.take() {
        mappings.push(p.finish(path)?);
    }

    let url = value_of(&url, "[jira].url", path, 0)?;
    let email = value_of(&email, "[jira].email", path, 0)?;
    let token = value_of(&token, "[jira].token", path, 0)?;

    let mut cfg = Config {
        jira: JiraConfig {
            // Sin barra final: `jira.rs` construye las rutas concatenando y
            // una barra de mas daria un `//rest/api/3` que Jira rechaza.
            url: url.trim_end_matches('/').to_string(),
            email,
            token: Secret::new(token),
        },
        mappings,
        path: path.to_path_buf(),
    };
    apply_env(&mut cfg);
    Ok(cfg)
}

/// Extrae el valor de una clave obligatoria distinguiendo los dos fallos:
/// no estaba (falta la clave) y estaba pero ilegible (fichero mal formado).
fn value_of(
    entry: &Option<Entry>,
    key: &str,
    path: &Path,
    fallback_line: usize,
) -> Result<String, ConfigError> {
    match entry {
        Some(e) => match &e.value {
            Some(v) if !v.is_empty() => Ok(v.clone()),
            // La clave aparece pero el valor no es un string entrecomillado
            // (comillas simples, un numero, un array...). No adivinamos.
            _ => Err(ConfigError::Malformed {
                path: path.to_path_buf(),
                line: e.line,
                reason: format!("{} has no usable value", key),
            }),
        },
        None => {
            if fallback_line > 0 {
                Err(ConfigError::Malformed {
                    path: path.to_path_buf(),
                    line: fallback_line,
                    reason: format!("this [[mapping]] block is missing {}", key),
                })
            } else {
                Err(ConfigError::MissingKey {
                    path: path.to_path_buf(),
                    key: key.to_string(),
                })
            }
        }
    }
}

/// Pisa las claves de `[jira]` con las variables de entorno. Permite probar
/// credenciales distintas sin editar el fichero.
fn apply_env(cfg: &mut Config) {
    if let Ok(v) = std::env::var(ENV_URL) {
        if !v.is_empty() {
            cfg.jira.url = v.trim_end_matches('/').to_string();
        }
    }
    if let Ok(v) = std::env::var(ENV_EMAIL) {
        if !v.is_empty() {
            cfg.jira.email = v;
        }
    }
    if let Ok(v) = std::env::var(ENV_TOKEN) {
        if !v.is_empty() {
            cfg.jira.token = Secret::new(v);
        }
    }
}

/// Corta la linea en el primer `#`. No intentamos respetar almohadillas dentro
/// de comillas: ninguna de nuestras claves (URL, email, token, ruta) las lleva,
/// y el caso raro degrada a "valor ausente", que ya sabemos reportar.
fn strip_comment(line: &str) -> &str {
    match line.find('#') {
        Some(i) => &line[..i],
        None => line,
    }
}

/// Devuelve la cabecera normalizada (`[jira]`, `[[mapping]]`) si la linea lo es.
fn section_header(t: &str) -> Option<&str> {
    if t.starts_with('[') && t.ends_with(']') {
        Some(t)
    } else {
        None
    }
}

/// Parte `clave = "valor"` en sus dos mitades.
///
/// El valor es `None` cuando no viene entre comillas dobles: es la senal de
/// "no se interpretarlo". Quien lo pida como obligatorio lo convertira en un
/// error de fichero mal formado con su numero de linea.
fn split_pair(t: &str) -> Option<(&str, Option<String>)> {
    let eq = t.find('=')?;
    let key = t[..eq].trim();
    if key.is_empty() {
        return None;
    }
    let rest = t[eq + 1..].trim();
    let value = unquote(rest);
    Some((key, value))
}

/// Desentrecomilla un valor. Solo comillas dobles en una sola linea.
fn unquote(s: &str) -> Option<String> {
    let b = s.as_bytes();
    // `len() >= 2` evita que un `"` suelto pase por cadena vacia entrecomillada.
    if b.len() >= 2 && b[0] == b'"' && b[b.len() - 1] == b'"' {
        // Cortamos por bytes en los extremos: las comillas son ASCII, asi que
        // los indices caen en frontera de caracter aunque el valor lleve
        // acentos o cualquier otro multibyte.
        Some(s[1..s.len() - 1].to_string())
    } else {
        None
    }
}

/// Si el fichero es legible por alguien mas que su dueno.
///
/// Solo lo consulta `--jira-check`, que es donde el aviso tiene sentido: al
/// arrancar la TUI seria ruido recurrente y metería un canal de UI aqui dentro.
#[cfg(unix)]
pub fn is_world_or_group_readable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(path) {
        Ok(m) => m.permissions().mode() & 0o077 != 0,
        // Si no podemos mirar los permisos no inventamos un aviso.
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// El fichero real del usuario, tal cual: `url= "..."` con el espacio
    /// desplazado, `email="..."` sin espacios y dos `[[mapping]]` pegados.
    /// Tiene que funcionar SIN reescribirlo.
    const REAL: &str = r#"[jira]
url= "https://revoluciontech.atlassian.net"
email="javier.abrego@revoluciontech.org"
token="abc123"

[[mapping]]
jira_project = "revolucionmusic"
repo = "/home/ubuntu/me/revolucionmusic.com"
[[mapping]]
jira_project = "vortextual.com"
repo = "/home/ubuntu/me/vortextual.com"
"#;

    fn p() -> PathBuf {
        PathBuf::from("/test/config.toml")
    }

    #[test]
    fn parses_the_real_file() {
        let c = parse(REAL, &p()).expect("the user's real file must parse");
        assert_eq!(c.jira.url, "https://revoluciontech.atlassian.net");
        assert_eq!(c.jira.email, "javier.abrego@revoluciontech.org");
        assert_eq!(c.jira.token.expose(), "abc123");
        assert_eq!(
            c.mappings,
            vec![
                Mapping {
                    jira_project: "revolucionmusic".into(),
                    repo: "/home/ubuntu/me/revolucionmusic.com".into(),
                },
                Mapping {
                    jira_project: "vortextual.com".into(),
                    repo: "/home/ubuntu/me/vortextual.com".into(),
                },
            ]
        );
    }

    #[test]
    fn trailing_slash_in_url_is_dropped() {
        let src = "[jira]\nurl = \"https://x.atlassian.net/\"\nemail = \"a@b.c\"\ntoken = \"t\"\n";
        let c = parse(src, &p()).expect("must parse");
        assert_eq!(c.jira.url, "https://x.atlassian.net");
    }

    #[test]
    fn comments_and_blank_lines_are_ignored() {
        let src = r#"
# esto es un comentario

[jira]
url = "https://x.atlassian.net"   # comentario al final
email = "a@b.c"
token = "t"

# otro comentario
"#;
        let c = parse(src, &p()).expect("must parse");
        assert_eq!(c.jira.url, "https://x.atlassian.net");
        assert_eq!(c.jira.email, "a@b.c");
        assert!(c.mappings.is_empty());
    }

    #[test]
    fn unknown_sections_and_keys_are_ignored() {
        let src = r#"[whatever]
url = "https://evil.example"
nonsense = "x"

[jira]
url = "https://x.atlassian.net"
email = "a@b.c"
token = "t"
future_key = "ignored"
"#;
        let c = parse(src, &p()).expect("must parse");
        assert_eq!(c.jira.url, "https://x.atlassian.net");
    }

    #[test]
    fn unquoted_value_on_required_key_is_malformed() {
        let src = "[jira]\nurl = https://x.atlassian.net\nemail = \"a@b.c\"\ntoken = \"t\"\n";
        match parse(src, &p()) {
            Err(ConfigError::Malformed { line, .. }) => assert_eq!(line, 2),
            other => panic!("expected Malformed on line 2, got {:?}", other),
        }
    }

    #[test]
    fn single_quotes_are_not_supported() {
        let src = "[jira]\nurl = 'https://x.atlassian.net'\nemail = \"a@b.c\"\ntoken = \"t\"\n";
        assert!(matches!(
            parse(src, &p()),
            Err(ConfigError::Malformed { .. })
        ));
    }

    #[test]
    fn missing_token_is_a_missing_key() {
        let src = "[jira]\nurl = \"https://x.atlassian.net\"\nemail = \"a@b.c\"\n";
        match parse(src, &p()) {
            Err(ConfigError::MissingKey { key, .. }) => assert_eq!(key, "[jira].token"),
            other => panic!("expected MissingKey, got {:?}", other),
        }
    }

    #[test]
    fn incomplete_mapping_is_fatal() {
        let src = r#"[jira]
url = "https://x.atlassian.net"
email = "a@b.c"
token = "t"

[[mapping]]
jira_project = "only-the-project"
"#;
        match parse(src, &p()) {
            Err(ConfigError::Malformed { reason, .. }) => assert!(
                reason.contains("repo"),
                "the error must name the missing key, got: {}",
                reason
            ),
            other => panic!("expected Malformed, got {:?}", other),
        }
    }

    #[test]
    fn mapping_missing_project_is_fatal() {
        let src = r#"[jira]
url = "https://x.atlassian.net"
email = "a@b.c"
token = "t"

[[mapping]]
repo = "/tmp/x"
"#;
        assert!(matches!(
            parse(src, &p()),
            Err(ConfigError::Malformed { .. })
        ));
    }

    #[test]
    fn empty_file_reports_the_first_missing_key() {
        match parse("", &p()) {
            Err(ConfigError::MissingKey { key, .. }) => assert_eq!(key, "[jira].url"),
            other => panic!("expected MissingKey, got {:?}", other),
        }
    }

    #[test]
    fn keys_before_any_section_are_ignored() {
        // Sin cabecera no sabemos a que seccion pertenecen; no las adivinamos.
        let src = "url = \"https://x.atlassian.net\"\nemail = \"a@b.c\"\ntoken = \"t\"\n";
        assert!(matches!(
            parse(src, &p()),
            Err(ConfigError::MissingKey { .. })
        ));
    }

    #[test]
    fn missing_file_is_reported_as_missing() {
        let path = PathBuf::from("/nonexistent/ckan-test/config.toml");
        match load_from(&path) {
            Err(ConfigError::Missing { .. }) => {}
            other => panic!("expected Missing, got {:?}", other),
        }
    }

    #[test]
    fn values_tolerate_accents() {
        let src = "[jira]\nurl = \"https://x.atlassian.net\"\nemail = \"añó@b.c\"\ntoken = \"t\"\n";
        let c = parse(src, &p()).expect("must parse");
        assert_eq!(c.jira.email, "añó@b.c");
    }

    #[test]
    fn secret_never_shows_in_debug_output() {
        let s = Secret::new("super-secret-token");
        assert_eq!(format!("{:?}", s), "<redacted>");

        let c = parse(REAL, &p()).expect("must parse");
        let dump = format!("{:?}", c);
        assert!(
            !dump.contains("abc123"),
            "the token leaked through Debug: {}",
            dump
        );
    }

    #[test]
    fn error_messages_never_contain_the_token() {
        // Un fichero con token valido pero un mapping roto: el error viaja con
        // la config a medio construir, y aun asi no debe citar el secreto.
        let src = r#"[jira]
url = "https://x.atlassian.net"
email = "a@b.c"
token = "super-secret-token"

[[mapping]]
jira_project = "p"
"#;
        match parse(src, &p()) {
            Err(e) => {
                let msg = format!("{} {:?}", e, e);
                assert!(!msg.contains("super-secret-token"), "leaked: {}", msg);
            }
            Ok(_) => panic!("expected an error"),
        }
    }
}
