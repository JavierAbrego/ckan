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
//!   - `[[mapping]].prod_url` es OPCIONAL: dice donde vive en produccion lo que
//!     ese repo despliega, y solo la lee el prompt de la comprobacion (T16).
//!     Que falte no impide nada — se DICE que no consta. ckan no la abre nunca.
//!   - Solo es error fatal lo que impide operar: que falte `[jira].url`,
//!     `[jira].email` o `[jira].token`, o un `[[mapping]]` sin `jira_project`
//!     o sin `repo`; que `[jira].url` no sea `https://`; y que dos
//!     `[[mapping]]` repitan proyecto o repo.
//!   - Una clave CONOCIDA repetida NO entra en "lo desconocido que se ignora":
//!     es casi siempre una errata de edicion, asi que se avisa por stderr
//!     (aunque gane la ultima, como haria un TOML de verdad).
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

/// Unico esquema admitido en `[jira].url`.
///
/// No es una preferencia estetica: la autenticacion de Jira Cloud viaja en una
/// cabecera `Basic <base64>`, y base64 es reversible. Con `http://`, cualquiera
/// en la ruta lee el token en claro, y todo el trabajo de `Secret` (Debug
/// manual, sin Serialize, `expose()` como senal de alarma) queda anulado por la
/// red. No hay opt-in para saltarselo a proposito: el goal fija Jira Cloud, que
/// es HTTPS siempre, asi que un `http://` aqui solo puede ser una errata, y una
/// valvula de escape no protege de una errata, solo la legitima.
const REQUIRED_SCHEME: &str = "https://";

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
    /// DONDE VIVE EN PRODUCCION lo que se despliega de este repo, si consta.
    ///
    /// # POR QUE ES OPCIONAL Y NO OBLIGATORIA
    ///
    /// Porque ningun `config.toml` existente la lleva, y hacerla obligatoria
    /// dejaria a todos los usuarios con un ckan que no arranca por un dato que
    /// solo hace falta en el ULTIMO paso del recorrido. Mismo criterio —y mismo
    /// precedente— que `store::PublishedPr::url`: un campo nuevo entra como
    /// `Option` y nada de lo que ya hay deja de encajar.
    ///
    /// # LO QUE FALTA SE DICE, NO SE INVENTA
    ///
    /// Cuando es `None` el prompt de la comprobacion lo DICE con todas las letras
    /// (ver `orchestrator::NO_PROD_URL`). Componerla a partir del nombre del
    /// proyecto daria una url plausible y equivocada, y aqui el precio de
    /// equivocarse es mandar a alguien a MIRAR EL SITIO DE OTRO —o el de nadie— y
    /// dar por buena la produccion a partir de lo que vea ahi.
    ///
    /// ckan NUNCA la abre: es texto que viaja al prompt del pane. El unico modulo
    /// con HTTP es `jira.rs`.
    pub prod_url: Option<String>,
}

/// The optional `[api]` section: the port of the HTTP control API.
///
/// It is an `Option` in `Config` and not a field with a default value on
/// purpose: the ABSENCE of the section is what turns the API off. With a default
/// port, anyone who does not write the section would open a listener without
/// meaning to, and that would change the behaviour of those who do not use the
/// API. See the API architecture decision: off unless configured.
///
/// It carries the port and the running cap. The address is NOT configurable:
/// `api.rs` binds loopback (`127.0.0.1`) as a literal, and that is the security
/// property of an API with no auth. Letting the host be chosen here would reopen
/// that hole.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiConfig {
    pub port: u16,
    /// The hard cap of developments running at once per project, enforced by
    /// `POST /start/<KEY>` (see `api.rs`). Written as
    /// `running_cap = <n>` in `[api]`; `DEFAULT_RUNNING_CAP` when absent, so
    /// every `[api]` section written before the key existed keeps the cap of 3
    /// it always had.
    pub running_cap: usize,
}

/// The running cap when `[api]` does not write `running_cap`. It is the value
/// the cap had while it was a constant, so leaving the key out changes nothing.
pub const DEFAULT_RUNNING_CAP: usize = 3;

/// The accepted range for `[api].running_cap`. 0 would make every start a 409
/// (an API that can never start anything is a typo, not a setting), and the top
/// bound keeps a typo like `30` from launching a swarm of agents against one
/// repo at once.
pub const RUNNING_CAP_RANGE: std::ops::RangeInclusive<usize> = 1..=10;

#[derive(Debug, Clone)]
pub struct Config {
    pub jira: JiraConfig,
    pub mappings: Vec<Mapping>,
    /// The HTTP control API, ONLY if the user wrote `[api]` with its port.
    /// `None` is the state of every `config.toml` that already exists and means
    /// the API is off: `main.rs` starts no thread.
    pub api: Option<ApiConfig>,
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
    /// `[api].port` is written but is not a valid port (empty, non-numeric, 0
    /// or outside 1..=65535). It was written on purpose, so we abort instead of
    /// starting with the API silently off.
    InvalidPort {
        path: PathBuf,
        line: usize,
        value: String,
    },
    /// `[api].running_cap` is written but is not an integer in
    /// `RUNNING_CAP_RANGE` (empty, non-numeric, 0, too big). Same philosophy as
    /// `InvalidPort`: it was written on purpose, so we abort instead of silently
    /// falling back to the default cap.
    InvalidRunningCap {
        path: PathBuf,
        line: usize,
        value: String,
    },
    /// `[jira].url` no usa https. `origin` dice de donde salio el valor,
    /// porque la variable de entorno no tiene numero de linea que citar.
    InsecureUrl { origin: UrlOrigin, url: String },
    /// Dos `[[mapping]]` comparten proyecto o repo. El mapeo tiene que ser uno
    /// a uno: es el invariante del que cuelgan el worktree por tarea y el
    /// limite de tareas activas por proyecto.
    DuplicateMapping {
        path: PathBuf,
        /// `jira_project` o `repo`.
        field: String,
        value: String,
        first_line: usize,
        second_line: usize,
    },
}

/// De donde salio la url que resulto no ser https. Determina que se le puede
/// decir al usuario para arreglarla: una linea del fichero, o la variable de
/// entorno que la piso.
#[derive(Debug)]
pub enum UrlOrigin {
    File { path: PathBuf, line: usize },
    Env { var: &'static str },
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
            ConfigError::InvalidPort { path, line, value } => write!(
                f,
                "{}:{}: [api].port must be a number between 1 and 65535; got \"{}\". \
Write it as port = 1988, or remove the [api] section to turn the API off.",
                path.display(),
                line,
                value
            ),
            ConfigError::InvalidRunningCap { path, line, value } => write!(
                f,
                "{}:{}: [api].running_cap must be a whole number between {} and {}; got \"{}\". \
Write it as running_cap = {}, or remove the line to use the default of {}.",
                path.display(),
                line,
                RUNNING_CAP_RANGE.start(),
                RUNNING_CAP_RANGE.end(),
                value,
                DEFAULT_RUNNING_CAP,
                DEFAULT_RUNNING_CAP
            ),
            ConfigError::InsecureUrl { origin, url } => {
                match origin {
                    UrlOrigin::File { path, line } => write!(
                        f,
                        "{}:{}: [jira].url must use https:// — an API token sent over http travels in clear text. \
Change it to https://{}",
                        path.display(),
                        line,
                        host_and_path(url)
                    ),
                    UrlOrigin::Env { var } => write!(
                        f,
                        "{} must use https:// — an API token sent over http travels in clear text. \
Unset {} or point it at an https:// site.",
                        var, var
                    ),
                }
            }
            ConfigError::DuplicateMapping {
                path,
                field,
                value,
                first_line,
                second_line,
            } => write!(
                f,
                "{}:{}: {} \"{}\" is already mapped on line {}. Each Jira project maps to exactly one repo \
and each repo to exactly one project. Remove or fix one of the two [[mapping]] blocks.",
                path.display(),
                second_line,
                field,
                value,
                first_line
            ),
        }
    }
}

/// La url sin su esquema, para poder sugerir la version https de lo que el
/// usuario escribio.
///
/// Corta por el primer `://` en vez de recortar el prefijo `http://`: el
/// esquema rechazado puede ser cualquiera (`ftp://`, `httpx://`, `HTTP://`) y
/// recortar solo uno producia consejos imposibles del estilo
/// `https://ftp://sitio`. Sin `://` no hay esquema que quitar y se devuelve tal
/// cual, que es justo lo que hay que anteponer.
fn host_and_path(url: &str) -> &str {
    match url.find("://") {
        Some(i) => &url[i + 3..],
        None => url,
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
    /// `[api]`, the optional section of the HTTP control API.
    Api,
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
    /// La url de produccion, OPCIONAL. No entra en `finish` como las otras dos:
    /// que falte no es un error, es el estado de todos los ficheros que ya
    /// existen.
    prod_url: Option<Entry>,
}

impl Pending {
    fn new(header_line: usize) -> Pending {
        Pending {
            header_line,
            project: None,
            repo: None,
            prod_url: None,
        }
    }

    /// Valida y cierra el bloque. Un mapeo a medias es error fatal: apuntaria
    /// trabajo al repo equivocado, y eso es peor que no arrancar.
    ///
    /// Devuelve tambien la linea de la cabecera: la comprobacion de duplicados
    /// la necesita para poder senalar los dos bloques implicados.
    fn finish(self, path: &Path) -> Result<(Mapping, usize), ConfigError> {
        let header_line = self.header_line;
        Ok((
            Mapping {
                jira_project: value_of(&self.project, "jira_project", path, header_line)?,
                repo: value_of(&self.repo, "repo", path, header_line)?,
                // OPCIONAL, y por eso NO pasa por `value_of`: aquel convierte la
                // ausencia en error fatal, que es lo correcto para las dos claves
                // sin las que ckan mandaria trabajo al repo equivocado y lo
                // contrario para esta.
                //
                // Un valor vacio (`prod_url = ""`) o no entrecomillado se trata
                // como AUSENTE, que es el contrato que el modulo ya declara para
                // lo que no sabe leer. Y aqui ademas es lo unico defendible: una
                // cadena vacia escrita en el prompt se leeria como una url y no
                // dice nada, mientras que "no consta" manda a preguntar. *Adivinar
                // un dato que no consta es peor que perderlo.*
                prod_url: self
                    .prod_url
                    .as_ref()
                    .and_then(|e| e.value.clone())
                    .filter(|v: &String| !v.trim().is_empty()),
            },
            header_line,
        ))
    }
}

fn parse(raw: &str, path: &Path) -> Result<Config, ConfigError> {
    let mut section = Section::None;

    let mut url: Option<Entry> = None;
    let mut email: Option<Entry> = None;
    let mut token: Option<Entry> = None;

    // The API port, if `[api]` is present. It accumulates just like the `[jira]`
    // keys: collected here and validated at the end. Its absence is NOT an
    // error, it is the API off.
    let mut api_port: Option<Entry> = None;
    // The running cap, if `[api]` writes it. Its absence is the default cap.
    let mut api_running_cap: Option<Entry> = None;

    // Cada `[[mapping]]` acumula en `pending` hasta que llega el siguiente
    // bloque o se acaba el fichero; entonces se valida y se vuelca aqui, con la
    // linea de su cabecera para poder citarla si resulta ser un duplicado.
    let mut mappings: Vec<(Mapping, usize)> = Vec::new();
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
                "[api]" => Section::Api,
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
                "url" => replace_key(&mut url, entry, "[jira].url", path),
                "email" => replace_key(&mut email, entry, "[jira].email", path),
                "token" => replace_key(&mut token, entry, "[jira].token", path),
                _ => {}
            },
            Section::Api => {
                // Both keys are bare INTEGERS (`port = 1988`,
                // `running_cap = 3`), so `split_pair` leaves them as an
                // unreadable value (`None`, its "not quoted" signal). The raw
                // token after the `=` is collected so it can be parsed as a
                // number below; this also accepts it quoted if the user writes
                // it so. The same duplicate guard as the other known keys.
                let (slot, name) = match key {
                    "port" => (&mut api_port, "[api].port"),
                    "running_cap" => (&mut api_running_cap, "[api].running_cap"),
                    _ => continue,
                };
                let raw = raw_value_after_eq(t).map(|s| s.to_string());
                replace_key(slot, Entry { value: raw, line: n }, name, path);
            }
            Section::Mapping => {
                if let Some(p) = pending.as_mut() {
                    match key {
                        "jira_project" => {
                            replace_key(&mut p.project, entry, "jira_project", path)
                        }
                        "repo" => replace_key(&mut p.repo, entry, "repo", path),
                        // Una clave CONOCIDA mas, aunque sea opcional: pasa por
                        // `replace_key` como las otras dos para que repetirla
                        // avise igual. Que sea opcional decide si su AUSENCIA es
                        // fatal, no si su duplicado es una errata.
                        "prod_url" => replace_key(&mut p.prod_url, entry, "prod_url", path),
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

    let url_entry_line = url.as_ref().map(|e| e.line).unwrap_or(0);
    let url = value_of(&url, "[jira].url", path, 0)?;
    let email = value_of(&email, "[jira].email", path, 0)?;
    let token = value_of(&token, "[jira].token", path, 0)?;

    // La url del fichero se valida ANTES de mirar el entorno, para que el error
    // cite la linea que hay que arreglar. Si luego una variable la pisa con
    // algo inseguro, el error saldra de `apply_env` nombrando la variable.
    require_https(
        &url,
        UrlOrigin::File {
            path: path.to_path_buf(),
            line: url_entry_line,
        },
    )?;

    check_one_to_one(&mappings, path)?;

    // The API is OPTIONAL: with no readable `[api].port`, `api` is `None` and
    // ckan opens no listener. A port WRITTEN but wrong (empty, non-numeric, 0 or
    // out of range) IS a fatal error: the user asked for the API on purpose, and
    // starting silently without it would hide a typo that leaves the API off.
    let api = build_api(&api_port, &api_running_cap, path)?;

    let mut cfg = Config {
        jira: JiraConfig {
            // Sin barra final: `jira.rs` construye las rutas concatenando y
            // una barra de mas daria un `//rest/api/3` que Jira rechaza.
            url: url.trim_end_matches('/').to_string(),
            email,
            token: Secret::new(token),
        },
        mappings: mappings.into_iter().map(|(m, _)| m).collect(),
        api,
        path: path.to_path_buf(),
    };
    apply_env(&mut cfg)?;
    Ok(cfg)
}

/// Guarda una clave conocida avisando si ya venia puesta.
///
/// El contrato del parser ignora en silencio "lo desconocido", pero una clave
/// CONOCIDA repetida no es eso: es casi siempre una errata de edicion (un
/// copia-pega, una url vieja debajo de la nueva). Gana la ultima, como haria un
/// TOML de verdad, pero en silencio el usuario editaria la linea que no vale.
fn replace_key(slot: &mut Option<Entry>, entry: Entry, key: &str, path: &Path) {
    if let Some(previous) = slot.as_ref() {
        eprintln!(
            "ckan: warning: {}:{}: {} was already set on line {}; the value on line {} wins. \
Remove the one you do not want.",
            path.display(),
            entry.line,
            key,
            previous.line,
            entry.line
        );
    }
    *slot = Some(entry);
}

/// Exige `https://` en la base del sitio de Jira.
///
/// Ver `REQUIRED_SCHEME`: sin TLS el token viaja en claro. Se rechaza tambien
/// el esquema ausente (`revoluciontech.atlassian.net`) y cualquier otro
/// (`ftp://`), porque nada de eso llega cifrado a Jira.
fn require_https(url: &str, origin: UrlOrigin) -> Result<(), ConfigError> {
    // Comparacion sin distinguir mayusculas: el esquema no es sensible a ellas
    // (`HTTPS://` es igual de valido) y rechazarlo seria un falso positivo.
    let head: String = url.chars().take(REQUIRED_SCHEME.len()).collect();
    if head.eq_ignore_ascii_case(REQUIRED_SCHEME) {
        return Ok(());
    }
    Err(ConfigError::InsecureUrl {
        origin,
        url: url.to_string(),
    })
}

/// Exige que el mapeo repo <-> proyecto sea uno a uno en las dos direcciones.
///
/// No es una comprobacion cosmetica: con un proyecto repetido se abririan dos
/// worktrees sobre el mismo repo, y con un repo repetido el limite de tareas
/// activas por proyecto contaria mal. Los dos fallos apareceran mucho mas
/// tarde y como comportamiento erratico, asi que se cortan aqui.
fn check_one_to_one(mappings: &[(Mapping, usize)], path: &Path) -> Result<(), ConfigError> {
    // Se compara la ruta CANONICA, no la cadena escrita: la regla uno a uno es
    // sobre el repositorio fisico, y `/x/ckan`, `/x/ckan/` y `/x/../x/ckan` son
    // el mismo repo. Comparando cadenas, una barra final del autocompletado del
    // shell colaria un duplicado que luego abre dos worktrees sobre el mismo
    // clon. Se resuelve una sola vez por mapeo para no canonicalizar lo mismo
    // dentro del bucle.
    let repos: Vec<String> = mappings
        .iter()
        .map(|(m, _)| canonical_repo(&m.repo))
        .collect();

    for (i, (m, line)) in mappings.iter().enumerate() {
        for (j, (earlier, earlier_line)) in mappings[..i].iter().enumerate() {
            // El proyecto se compara sin distinguir mayusculas porque Jira
            // tampoco las distingue al resolverlo: "RM" y "rm" son el mismo.
            if earlier.jira_project.eq_ignore_ascii_case(&m.jira_project) {
                return Err(ConfigError::DuplicateMapping {
                    path: path.to_path_buf(),
                    field: "jira_project".into(),
                    value: m.jira_project.clone(),
                    first_line: *earlier_line,
                    second_line: *line,
                });
            }
            if repos[j] == repos[i] {
                return Err(ConfigError::DuplicateMapping {
                    path: path.to_path_buf(),
                    field: "repo".into(),
                    value: m.repo.clone(),
                    first_line: *earlier_line,
                    second_line: *line,
                });
            }
        }
    }
    Ok(())
}

/// La ruta del repo en forma comparable: canonica si existe, la cadena tal cual
/// si no.
///
/// `canonicalize` resuelve de una vez la barra final, los `..` y los symlinks,
/// que es exactamente lo que separa "dos rutas escritas distinto" de "dos repos
/// distintos". Que no exista NO es un error aqui: `config.rs` valida la forma de
/// la configuracion y es `check_repo()` en `jira_check.rs` quien reporta la
/// inexistencia al ejecutar. Cayendo a la cadena, un duplicado literal sobre una
/// ruta inexistente se sigue detectando y dos rutas inexistentes distintas
/// siguen pasando.
fn canonical_repo(repo: &str) -> String {
    match std::fs::canonicalize(repo) {
        Ok(p) => p.to_string_lossy().into_owned(),
        Err(_) => repo.to_string(),
    }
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
///
/// El override de la url pasa por la MISMA exigencia de https que el fichero:
/// si no, la regla se saltaria exportando una variable, que es justo el camino
/// mas facil de tomar y el mas facil de olvidar puesto.
fn apply_env(cfg: &mut Config) -> Result<(), ConfigError> {
    if let Ok(v) = std::env::var(ENV_URL) {
        if !v.is_empty() {
            require_https(&v, UrlOrigin::Env { var: ENV_URL })?;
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
    Ok(())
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

/// Builds the `[api]` section from the parsed port and running cap, or `None`
/// if the port was absent.
///
/// The ABSENCE of a port is `None`: the API off, the state of every
/// `config.toml` that already exists. A port PRESENT but unreadable
/// (non-numeric, 0, out of range) is a fatal error, because it was written on
/// purpose and starting silently without it would hide the typo. The running
/// cap follows the same rule: absent is `DEFAULT_RUNNING_CAP`, written but
/// invalid is fatal. It is validated even without a port, so a typo in it never
/// hides behind an API that happens to be off today.
fn build_api(
    api_port: &Option<Entry>,
    api_running_cap: &Option<Entry>,
    path: &Path,
) -> Result<Option<ApiConfig>, ConfigError> {
    let running_cap = build_running_cap(api_running_cap, path)?;
    let Some(entry) = api_port else {
        return Ok(None);
    };
    // `value` is `None` when the line was `port =` with nothing useful to the
    // right; it is treated as an invalid port, which is what it is.
    let raw = entry.value.clone().unwrap_or_default();
    // Port 0 is rejected on purpose: it means "the system picks one", which for
    // a control API with an agreed port (1988) makes no sense and would leave
    // the coordinator not knowing where to connect. `u16` already caps the top
    // at 65535.
    match raw.trim().parse::<u16>() {
        Ok(port) if port != 0 => Ok(Some(ApiConfig { port, running_cap })),
        _ => Err(ConfigError::InvalidPort {
            path: path.to_path_buf(),
            line: entry.line,
            value: raw,
        }),
    }
}

/// Parses `[api].running_cap`: `DEFAULT_RUNNING_CAP` when absent, the number
/// when it is a whole number in `RUNNING_CAP_RANGE`, a fatal error otherwise.
fn build_running_cap(entry: &Option<Entry>, path: &Path) -> Result<usize, ConfigError> {
    let Some(entry) = entry else {
        return Ok(DEFAULT_RUNNING_CAP);
    };
    // `None` is `running_cap =` with nothing to the right: invalid, like an
    // empty port.
    let raw = entry.value.clone().unwrap_or_default();
    match raw.trim().parse::<usize>() {
        Ok(cap) if RUNNING_CAP_RANGE.contains(&cap) => Ok(cap),
        _ => Err(ConfigError::InvalidRunningCap {
            path: path.to_path_buf(),
            line: entry.line,
            value: raw,
        }),
    }
}

/// The raw text after the first `=`, already trimmed and unquoted if quoted.
///
/// Used for the API port, which is a bare integer and so does not go through
/// `unquote`. It accepts both forms (`port = 1988` and `port = "1988"`): if
/// quoted, `unquote` strips it; if not, it is returned as is for the numeric
/// parse to validate. `None` if there is no `=` or nothing useful to the right.
fn raw_value_after_eq(t: &str) -> Option<&str> {
    let eq = t.find('=')?;
    let rest = t[eq + 1..].trim();
    if rest.is_empty() {
        return None;
    }
    // `port = "1988"` is as valid as `port = 1988`. If quoted, the quotes are
    // trimmed, which are ASCII and fall on a char boundary; this returns a
    // borrowed view (`&str`) instead of the `String` `unquote` gives, so the
    // signature does not change. If not, it is returned as is and the numeric
    // parse decides whether it holds.
    if unquote(rest).is_some() {
        Some(rest.trim_matches('"'))
    } else {
        Some(rest)
    }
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
/// arrancar la TUI seria ruido recurrente y meteria un canal de UI aqui dentro.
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
                    // EL FICHERO REAL DEL USUARIO NO LLEVA `prod_url`, y tiene
                    // que seguir parseando sin tocarlo: por eso el campo es
                    // `Option` y no una clave mas de `finish`.
                    prod_url: None,
                },
                Mapping {
                    jira_project: "vortextual.com".into(),
                    repo: "/home/ubuntu/me/vortextual.com".into(),
                    prod_url: None,
                },
            ]
        );
    }

    #[test]
    fn without_an_api_section_the_api_is_off() {
        // The user's real file has no `[api]`: the API must stay off (`None`),
        // which is what makes `ckan --jira` open no thread and take no port.
        let c = parse(REAL, &p()).expect("must parse");
        assert_eq!(c.api, None);
    }

    #[test]
    fn an_api_section_with_a_port_turns_it_on() {
        let src = format!("{}\n[api]\nport = 1988\n", REAL);
        let c = parse(&src, &p()).expect("must parse");
        assert_eq!(c.api, Some(ApiConfig { port: 1988, running_cap: DEFAULT_RUNNING_CAP }));
    }

    #[test]
    fn the_api_port_may_be_quoted_or_bare() {
        let bare = format!("{}\n[api]\nport = 1988\n", REAL);
        let quoted = format!("{}\n[api]\nport = \"1988\"\n", REAL);
        assert_eq!(
            parse(&bare, &p()).unwrap().api,
            parse(&quoted, &p()).unwrap().api
        );
        assert_eq!(parse(&bare, &p()).unwrap().api, Some(ApiConfig { port: 1988, running_cap: DEFAULT_RUNNING_CAP }));
    }

    #[test]
    fn a_non_numeric_api_port_is_rejected() {
        // Written on purpose but wrong: we abort instead of starting with the
        // API silently off, which would hide the typo.
        let src = format!("{}\n[api]\nport = nope\n", REAL);
        let err = parse(&src, &p()).expect_err("a bad port must abort");
        assert!(matches!(err, ConfigError::InvalidPort { .. }));
    }

    #[test]
    fn port_zero_is_rejected() {
        // 0 means "the system picks one", which leaves the coordinator not
        // knowing where to connect. It is not a valid port for this API.
        let src = format!("{}\n[api]\nport = 0\n", REAL);
        let err = parse(&src, &p()).expect_err("port 0 must abort");
        assert!(matches!(err, ConfigError::InvalidPort { .. }));
    }

    #[test]
    fn a_port_out_of_range_is_rejected() {
        // 70000 > 65535: outside the range of a TCP port. `u16::parse` rejects it.
        let src = format!("{}\n[api]\nport = 70000\n", REAL);
        let err = parse(&src, &p()).expect_err("an out-of-range port must abort");
        assert!(matches!(err, ConfigError::InvalidPort { .. }));
    }

    #[test]
    fn without_running_cap_the_cap_is_the_default_of_3() {
        // Every `[api]` written before the key existed must keep the cap it
        // always had.
        let src = format!("{}\n[api]\nport = 1988\n", REAL);
        let api = parse(&src, &p()).unwrap().api.unwrap();
        assert_eq!(DEFAULT_RUNNING_CAP, 3);
        assert_eq!(api.running_cap, 3);
    }

    #[test]
    fn a_valid_running_cap_is_read() {
        let src = format!("{}\n[api]\nport = 1988\nrunning_cap = 5\n", REAL);
        let api = parse(&src, &p()).unwrap().api;
        assert_eq!(api, Some(ApiConfig { port: 1988, running_cap: 5 }));
    }

    #[test]
    fn the_running_cap_may_be_quoted_or_bare() {
        let bare = format!("{}\n[api]\nport = 1988\nrunning_cap = 7\n", REAL);
        let quoted = format!("{}\n[api]\nport = 1988\nrunning_cap = \"7\"\n", REAL);
        assert_eq!(parse(&bare, &p()).unwrap().api.unwrap().running_cap, 7);
        assert_eq!(parse(&quoted, &p()).unwrap().api.unwrap().running_cap, 7);
    }

    #[test]
    fn the_running_cap_bounds_are_accepted() {
        for cap in [1, 10] {
            let src = format!("{}\n[api]\nport = 1988\nrunning_cap = {}\n", REAL, cap);
            assert_eq!(parse(&src, &p()).unwrap().api.unwrap().running_cap, cap);
        }
    }

    #[test]
    fn an_invalid_running_cap_is_rejected() {
        // Written on purpose but wrong: abort instead of silently using the
        // default. 0 would block every start, 11 is over the ceiling, and the
        // rest are not whole numbers.
        for bad in ["0", "11", "nope", "-1", "2.5", "\"\""] {
            let src = format!("{}\n[api]\nport = 1988\nrunning_cap = {}\n", REAL, bad);
            let err = parse(&src, &p()).expect_err("a bad running_cap must abort");
            assert!(
                matches!(err, ConfigError::InvalidRunningCap { .. }),
                "{} must be InvalidRunningCap, got {:?}",
                bad,
                err
            );
            let msg = err.to_string();
            assert!(msg.contains("[api].running_cap"), "names the key: {}", msg);
        }
    }

    #[test]
    fn an_empty_running_cap_is_rejected() {
        let src = format!("{}\n[api]\nport = 1988\nrunning_cap =\n", REAL);
        let err = parse(&src, &p()).expect_err("an empty running_cap must abort");
        assert!(matches!(err, ConfigError::InvalidRunningCap { .. }));
    }

    #[test]
    fn a_duplicate_running_cap_keeps_the_last_value() {
        // Same rule as a duplicate port: the last line wins (with a warning on
        // stderr), it is not a fatal error.
        let src = format!(
            "{}\n[api]\nport = 1988\nrunning_cap = 2\nrunning_cap = 4\n",
            REAL
        );
        assert_eq!(parse(&src, &p()).unwrap().api.unwrap().running_cap, 4);
    }

    #[test]
    fn running_cap_may_come_before_port() {
        // The two keys land in separate slots and are only validated after the
        // loop, so their order inside `[api]` does not matter.
        let src = format!("{}\n[api]\nrunning_cap = 6\nport = 1988\n", REAL);
        assert_eq!(
            parse(&src, &p()).unwrap().api,
            Some(ApiConfig { port: 1988, running_cap: 6 })
        );
    }

    #[test]
    fn running_cap_under_a_second_api_header_is_read() {
        // A second `[api]` header reopens the same section: a `running_cap`
        // under it counts like one under the first, next to the earlier port.
        let src = format!(
            "{}\n[api]\nport = 1988\n\n[api]\nrunning_cap = 4\n",
            REAL
        );
        assert_eq!(
            parse(&src, &p()).unwrap().api,
            Some(ApiConfig { port: 1988, running_cap: 4 })
        );
    }

    #[test]
    fn an_invalid_running_cap_is_rejected_even_without_a_port() {
        // A typo in the cap must not hide behind an API that is off today.
        let src = format!("{}\n[api]\nrunning_cap = 0\n", REAL);
        let err = parse(&src, &p()).expect_err("a bad running_cap must abort");
        assert!(matches!(err, ConfigError::InvalidRunningCap { .. }));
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
    fn a_mapping_without_prod_url_still_parses_and_says_it_does_not_have_one() {
        // LA DIRECCION QUE OCURRE A TODOS LOS USUARIOS: el fichero que YA tienen,
        // leido por esta version. Ninguno lleva `prod_url`, asi que si el campo
        // fuera obligatorio ckan dejaria de arrancar para todos.
        //
        // Y lo que se comprueba no es solo que parsee: que el mapeo diga `None` en
        // vez de una cadena vacia. La diferencia es la que decide si el prompt
        // AVISA de que no consta o dibuja un hueco que se lee como una url.
        let src = r#"[jira]
url = "https://x.atlassian.net"
email = "a@b.c"
token = "t"

[[mapping]]
jira_project = "RM"
repo = "/tmp/rm"
"#;
        let c = parse(src, &p()).expect("un mapeo sin prod_url tiene que seguir parseando");
        assert_eq!(c.mappings.len(), 1);
        assert_eq!(
            c.mappings[0].prod_url, None,
            "lo que no consta se representa como `None`, no como cadena vacia"
        );
    }

    #[test]
    fn a_mapping_with_prod_url_carries_it_and_the_other_keys_survive() {
        // LA OTRA MITAD: cuando SI consta, llega entera. Y con dos bloques, para
        // que el segundo no herede el valor del primero — un `pending` mal cerrado
        // mandaria a mirar la produccion de otro proyecto.
        let src = r#"[jira]
url = "https://x.atlassian.net"
email = "a@b.c"
token = "t"

[[mapping]]
jira_project = "RM"
repo = "/tmp/rm"
prod_url = "https://revolucionmusic.com"
[[mapping]]
jira_project = "VT"
repo = "/tmp/vt"
"#;
        let c = parse(src, &p()).expect("must parse");
        assert_eq!(
            c.mappings,
            vec![
                Mapping {
                    jira_project: "RM".into(),
                    repo: "/tmp/rm".into(),
                    prod_url: Some("https://revolucionmusic.com".into()),
                },
                Mapping {
                    jira_project: "VT".into(),
                    repo: "/tmp/vt".into(),
                    prod_url: None,
                },
            ]
        );
    }

    #[test]
    fn an_empty_prod_url_reads_as_not_recorded() {
        // Una cadena vacia NO es una url: si se dejara pasar, el prompt escribiria
        // `production: ` y la sesion leeria un hueco donde tenia que haber un
        // sitio al que mirar. Se trata como ausente, que es lo que ES.
        let src = r#"[jira]
url = "https://x.atlassian.net"
email = "a@b.c"
token = "t"

[[mapping]]
jira_project = "RM"
repo = "/tmp/rm"
prod_url = "   "
"#;
        let c = parse(src, &p()).expect("must parse");
        assert_eq!(c.mappings[0].prod_url, None, "un valor vacio es «no consta»");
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
    fn an_http_url_is_fatal() {
        // El fallo que motiva la regla: una errata de una sola letra manda el
        // token en claro por la red.
        let src = "[jira]\nurl = \"http://x.atlassian.net\"\nemail = \"a@b.c\"\ntoken = \"t\"\n";
        match parse(src, &p()) {
            Err(e @ ConfigError::InsecureUrl { .. }) => {
                let msg = format!("{}", e);
                assert!(msg.contains("https://"), "must say what to do: {}", msg);
                assert!(
                    msg.contains("/test/config.toml:2"),
                    "must cite the line: {}",
                    msg
                );
            }
            other => panic!("expected InsecureUrl, got {:?}", other),
        }
    }

    #[test]
    fn a_url_without_a_scheme_is_fatal() {
        let src = "[jira]\nurl = \"x.atlassian.net\"\nemail = \"a@b.c\"\ntoken = \"t\"\n";
        assert!(matches!(
            parse(src, &p()),
            Err(ConfigError::InsecureUrl { .. })
        ));
    }

    #[test]
    fn an_unknown_scheme_is_fatal() {
        let src = "[jira]\nurl = \"ftp://x.atlassian.net\"\nemail = \"a@b.c\"\ntoken = \"t\"\n";
        assert!(matches!(
            parse(src, &p()),
            Err(ConfigError::InsecureUrl { .. })
        ));
    }

    #[test]
    fn the_suggested_url_drops_whatever_scheme_was_written() {
        // El consejo se construia recortando solo "http://", asi que con
        // cualquier otro esquema salia un "https://ftp://..." imposible de
        // teclear. El mensaje tiene que decir que hacer, y bien.
        for written in ["ftp://x.atlassian.net", "httpx://x.atlassian.net", "HTTP://x.atlassian.net"] {
            let src = format!(
                "[jira]\nurl = \"{}\"\nemail = \"a@b.c\"\ntoken = \"t\"\n",
                written
            );
            let e = parse(&src, &p()).expect_err("must be fatal");
            let msg = format!("{}", e);
            assert!(
                msg.contains("Change it to https://x.atlassian.net"),
                "must suggest a usable url for {}: {}",
                written,
                msg
            );
            assert!(
                !msg.contains("https://ftp") && !msg.contains("https://http"),
                "must not suggest a doubled scheme for {}: {}",
                written,
                msg
            );
        }
    }

    #[test]
    fn the_scheme_is_case_insensitive() {
        let src = "[jira]\nurl = \"HTTPS://x.atlassian.net\"\nemail = \"a@b.c\"\ntoken = \"t\"\n";
        assert!(parse(src, &p()).is_ok(), "HTTPS:// is a valid scheme");
    }

    #[test]
    fn the_env_override_must_also_be_https() {
        // Mismo camino que recorre `apply_env`, sin tocar el entorno del
        // proceso: las variables son globales y otro test en paralelo las veria.
        let e = require_https(
            "http://127.0.0.1:18099",
            UrlOrigin::Env { var: ENV_URL },
        )
        .expect_err("http:// from the environment must be fatal");
        let msg = format!("{}", e);
        assert!(msg.contains(ENV_URL), "must name the variable: {}", msg);
        assert!(msg.contains("https://"), "must say what to do: {}", msg);
        assert!(
            require_https("https://x.atlassian.net", UrlOrigin::Env { var: ENV_URL }).is_ok()
        );
    }

    #[test]
    fn two_repos_for_the_same_project_are_fatal() {
        let src = r#"[jira]
url = "https://x.atlassian.net"
email = "a@b.c"
token = "t"

[[mapping]]
jira_project = "revolucionmusic"
repo = "/home/ubuntu/me/revolucionmusic.com"
[[mapping]]
jira_project = "REVOLUCIONMUSIC"
repo = "/home/ubuntu/me/vortextual.com"
"#;
        match parse(src, &p()) {
            Err(ConfigError::DuplicateMapping { field, value, .. }) => {
                assert_eq!(field, "jira_project");
                assert_eq!(value, "REVOLUCIONMUSIC");
            }
            other => panic!("expected DuplicateMapping, got {:?}", other),
        }
    }

    #[test]
    fn two_projects_for_the_same_repo_are_fatal() {
        let src = r#"[jira]
url = "https://x.atlassian.net"
email = "a@b.c"
token = "t"

[[mapping]]
jira_project = "revolucionmusic"
repo = "/home/ubuntu/me/ckan"
[[mapping]]
jira_project = "vortextual.com"
repo = "/home/ubuntu/me/ckan"
"#;
        match parse(src, &p()) {
            Err(e @ ConfigError::DuplicateMapping { .. }) => {
                let msg = format!("{}", e);
                assert!(msg.contains("repo"), "must name the field: {}", msg);
                assert!(
                    msg.contains("/home/ubuntu/me/ckan"),
                    "must name the duplicate: {}",
                    msg
                );
                // Las dos lineas de cabecera implicadas: 6 y 9.
                assert!(msg.contains(":9:"), "must point at the second block: {}", msg);
                assert!(msg.contains("line 6"), "must cite the first block: {}", msg);
            }
            other => panic!("expected DuplicateMapping, got {:?}", other),
        }
    }

    /// Dos `[[mapping]]` con proyectos distintos y las rutas que se le pasen.
    fn two_repos(a: &str, b: &str) -> String {
        format!(
            "[jira]\nurl = \"https://x.atlassian.net\"\nemail = \"a@b.c\"\ntoken = \"t\"\n\n\
[[mapping]]\njira_project = \"revolucionmusic\"\nrepo = \"{}\"\n\
[[mapping]]\njira_project = \"vortextual.com\"\nrepo = \"{}\"\n",
            a, b
        )
    }

    #[test]
    fn the_same_repo_written_differently_is_still_a_duplicate() {
        // El caso que se colaba: la regla uno a uno es sobre el repo fisico, y
        // una barra final del autocompletado del shell o un `..` no lo cambian.
        // Se usa el propio repo de ckan porque tiene que EXISTIR para que la
        // canonicalizacion tenga algo que resolver.
        let dir = std::env::current_dir().expect("test needs a working directory");
        let name = dir
            .file_name()
            .expect("the working directory has a name")
            .to_string_lossy()
            .into_owned();
        let here = dir.to_string_lossy().into_owned();
        for equivalent in [format!("{}/", here), format!("{}/../{}", here, name)] {
            let src = two_repos(&here, &equivalent);
            match parse(&src, &p()) {
                Err(ConfigError::DuplicateMapping { field, .. }) => assert_eq!(field, "repo"),
                other => panic!("{} must duplicate {}, got {:?}", equivalent, here, other),
            }
        }
    }

    #[test]
    fn distinct_missing_repos_are_not_a_duplicate() {
        // Una ruta inexistente no puede canonicalizarse, y ese caso NO es de
        // este modulo: lo reporta `check_repo()` al ejecutar el diagnostico.
        let src = two_repos("/nonexistent/ckan-test/a", "/nonexistent/ckan-test/b");
        assert!(
            parse(&src, &p()).is_ok(),
            "a missing path must not be turned into a duplicate here"
        );
    }

    #[test]
    fn identical_missing_repos_are_still_a_duplicate() {
        // Sin canonicalizacion posible se compara la cadena, asi que el
        // duplicado literal se sigue viendo.
        let src = two_repos("/nonexistent/ckan-test/a", "/nonexistent/ckan-test/a");
        match parse(&src, &p()) {
            Err(ConfigError::DuplicateMapping { field, .. }) => assert_eq!(field, "repo"),
            other => panic!("expected DuplicateMapping, got {:?}", other),
        }
    }

    #[test]
    fn distinct_mappings_are_accepted() {
        // La config real del usuario: dos proyectos distintos, dos repos
        // distintos. La comprobacion de duplicados no debe estorbarla.
        let c = parse(REAL, &p()).expect("the real file must still parse");
        assert_eq!(c.mappings.len(), 2);
    }

    #[test]
    fn a_repeated_known_key_keeps_the_last_value() {
        // Ademas del aviso por stderr (que no capturamos aqui), el
        // comportamiento tiene que ser el de un TOML de verdad: gana la ultima.
        let src = r#"[jira]
url = "https://old.atlassian.net"
url = "https://new.atlassian.net"
email = "a@b.c"
token = "t"
"#;
        let c = parse(src, &p()).expect("must parse");
        assert_eq!(c.jira.url, "https://new.atlassian.net");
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
