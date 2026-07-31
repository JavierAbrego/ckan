//! Cliente de la API REST de Jira Cloud.
//!
//! FRONTERA: este es el UNICO modulo que hace HTTP, igual que `tmux.rs` es el
//! unico que invoca tmux. Nadie mas construye peticiones ni interpreta codigos
//! de estado.
//!
//! Complementaria a esa regla: `jira.rs` NUNCA lee de disco. Las credenciales
//! llegan siempre como parametro desde `config.rs`. Asi el cliente se puede
//! ejercitar con credenciales de prueba sin tocar el fichero del usuario, y no
//! hay dos sitios que sepan donde vive la configuracion.
//!
//! Lo que expone son metodos de DOMINIO (`list_stories`), no un `get(path)`
//! generico: si la forma de la API se filtrase a los llamantes, cambiar de
//! endpoint obligaria a tocarlos a todos.

use crate::config::{JiraConfig, Secret};
use serde::Deserialize;
use std::fmt;
use std::time::Duration;

/// SUPUESTO FRAGIL: la version de la API de Jira Cloud va incrustada en la
/// ruta. Atlassian ya ha roto compatibilidad entre la 2 y la 3 (el campo
/// `description` paso de texto plano a un documento ADF), asi que esto no es
/// un detalle cosmetico: el dia que haya una v4, este es el unico sitio que
/// tocar. Mismo criterio que los patrones de titulo de pane en `tmux.rs`.
const API_BASE: &str = "/rest/api/3";

/// Endpoint de busqueda por JQL. En la v3 el antiguo `/search` quedo obsoleto
/// en favor de `/search/jql`, que pagina por token en vez de por offset.
const SEARCH_PATH: &str = "/search/jql";

/// Endpoint de identidad ("quien soy con estas credenciales").
///
/// SUPUESTO FRAGIL, y el motivo de que exista `verify_credentials`: MEDIDO
/// contra el Jira real, `/search/jql` con un token invalido NO responde 401,
/// responde 200 con `{"issues":[],"isLast":true}`. Es decir, unas credenciales
/// rotas son indistinguibles de un proyecto vacio si solo se mira la busqueda.
/// `/myself` si devuelve 401 limpio, asi que la autenticacion se comprueba
/// aqui y no se deduce del resultado de una busqueda.
const MYSELF_PATH: &str = "/myself";

/// Endpoint de busqueda de proyectos.
///
/// SUPUESTO FRAGIL, y el motivo de que exista `resolve_project`: MEDIDO contra
/// el Jira real, `/search/jql` con una clave de proyecto inexistente NO
/// responde 404 ni 400, responde 200 con `{"issues":[],"isLast":true}` (lo
/// mismo que devuelve un proyecto vacio de verdad). Es el mismo problema que
/// con las credenciales: "sin resultados" de Jira nunca significa "sin
/// resultados". Por eso la existencia del proyecto se comprueba aqui y no se
/// deduce de la busqueda.
///
/// Se usa `/project/search` y no `/project/{key}`, que seria lo obvio, porque
/// `/project/{key}` SOLO acepta la clave (`RM`) y devuelve 404 para el nombre
/// (`revolucionmusic`). El config.toml del usuario mapea nombres, que JQL si
/// resuelve; con `/project/{key}` una configuracion que hoy funciona pasaria a
/// fallar. `/project/search` acepta ambos, igual que JQL.
const PROJECT_SEARCH_PATH: &str = "/project/search";

/// Campos que pedimos explicitamente. Sin esto Jira devuelve el issue entero
/// (decenas de campos, incluido el ADF de la descripcion): kilobytes por story
/// que ni deserializamos.
const SEARCH_FIELDS: &str = "summary,status";

/// Cuantos issues por pagina. El maximo que acepta Jira es 100; pedimos eso
/// para gastar el minimo de peticiones en proyectos con muchas stories.
const PAGE_SIZE: &str = "100";

/// Tope de paginas por proyecto. Cortafuegos contra un bucle infinito si Jira
/// devolviese siempre un token de continuacion: preferimos una lista truncada
/// a un proceso colgado pidiendo paginas para siempre.
const MAX_PAGES: usize = 50;

/// Timeouts explicitos. Sin esto `ureq` espera indefinidamente y un Jira que
/// no responde congela el hilo que llama. Son generosos para una red lenta
/// pero finitos: siempre se acaba devolviendo un error accionable.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Una story tal y como la usamos. Deliberadamente plana y minima.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Story {
    /// La clave visible (`RM-42`). Es lo que identifica al issue de cara al
    /// usuario y en las URLs.
    pub key: String,
    pub summary: String,
    /// Nombre del estado ("To Do", "In Progress"). Texto libre configurable
    /// por proyecto: es lo que se muestra, y tambien por lo que se agrupa en
    /// columnas (ver `jira_board.rs`).
    pub status: String,
    /// Categoria del estado segun Jira (`new` / `indeterminate` / `done`).
    ///
    /// Se usa para UNA sola cosa: saber si el estado es terminal, porque el
    /// nombre "Done" es configurable y cada proyecto puede llamarlo distinto.
    /// NO se usa para repartir en columnas: MEDIDO contra los proyectos
    /// reales, `Blocked`, `In Review` y `To Do` comparten categoria `new`, que
    /// es justo lo que el tablero necesita distinguir, y ademas la categoria de
    /// un mismo estado cambia entre proyectos (`In Review` es `indeterminate`
    /// en RM y `new` en VT).
    ///
    /// No cuesta una peticion extra: el `fields=summary,status` que ya se pide
    /// trae el objeto `statusCategory` anidado.
    pub status_category: String,
}

#[derive(Debug)]
pub enum JiraError {
    /// Credenciales rechazadas (401) o sin permiso sobre el recurso (403).
    Unauthorized { status: u16, url: String },
    /// El proyecto no existe o no es visible con estas credenciales.
    ProjectNotFound { project: String },
    /// Cualquier otro codigo de estado inesperado.
    Http {
        status: u16,
        url: String,
        body: String,
    },
    /// No se pudo hablar con el servidor (DNS, TLS, timeout, cable).
    Network { url: String, source: String },
    /// Respondio, pero con algo que no encaja con lo que esperabamos.
    BadResponse { url: String, source: String },
}

impl fmt::Display for JiraError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            JiraError::Unauthorized { status, url } => write!(
                f,
                "Jira rejected the credentials ({} from {}). Check [jira].email and [jira].token: \
the token must be an Atlassian API token for that account, not your password, and it must not be revoked. \
Create one at https://id.atlassian.com/manage-profile/security/api-tokens",
                status, url
            ),
            JiraError::ProjectNotFound { project } => write!(
                f,
                "project {} does not exist or is not visible to this account. \
Check the project key in the [[mapping]] block and that the account can browse that project.",
                project
            ),
            JiraError::Http { status, url, body } => write!(
                f,
                "{} answered {} for {}{}",
                // Cuando el cuerpo no es de Jira, decir "Jira answered" seria
                // afirmar justo lo que esta en duda.
                if body == NOT_A_JIRA { "the server" } else { "Jira" },
                status,
                url,
                if body.is_empty() {
                    String::new()
                } else {
                    format!(": {}", body)
                }
            ),
            JiraError::Network { url, source } => write!(
                f,
                "cannot reach {}: {}. Check the network and that [jira].url points at your Atlassian site.",
                url, source
            ),
            JiraError::BadResponse { url, source } => write!(
                f,
                "unexpected answer from {}: {}. The Jira API may have changed.",
                url, source
            ),
        }
    }
}

/// Cliente ligado a un sitio de Jira y a unas credenciales.
///
/// Sin `Debug` derivado: la cabecera de autenticacion lleva el token en base64,
/// que es reversible. Un `{:?}` sobre el cliente lo filtraria en claro.
pub struct JiraClient {
    base: String,
    /// Valor completo de la cabecera `Authorization`, ya montado. Se calcula
    /// una vez y se guarda envuelto en `Secret` por la misma razon que el
    /// token: base64 no es cifrado.
    auth: Secret,
    agent: ureq::Agent,
}

impl JiraClient {
    pub fn new(cfg: &JiraConfig) -> JiraClient {
        // Auth basica de Jira Cloud: email + API token. El par va en base64,
        // que NO protege nada; es solo el transporte que exige el estandar.
        // Lo que protege de verdad es el TLS, y por eso `config.rs` rechaza al
        // parsear cualquier url que no sea https:// (ver REQUIRED_SCHEME): sin
        // esa garantia previa, esta cabecera saldria en claro por la red.
        let raw = format!("{}:{}", cfg.email, cfg.token.expose());
        let auth = format!("Basic {}", base64(raw.as_bytes()));

        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .timeout_recv_response(Some(READ_TIMEOUT))
            .timeout_recv_body(Some(READ_TIMEOUT))
            // Que un 4xx no sea un error de transporte: queremos el codigo
            // para distinguir credenciales malas (401) de proyecto inexistente
            // (404), y con el error generico de ureq se perderia el matiz.
            .http_status_as_error(false)
            .build()
            .into();

        JiraClient {
            base: cfg.url.clone(),
            auth: Secret::new(auth),
            agent,
        }
    }

    /// Comprueba que las credenciales valen y devuelve con quien se conecta.
    ///
    /// Hay que llamarlo ANTES de listar: ver el comentario de `MYSELF_PATH`.
    /// Una busqueda con token invalido devuelve 200 y cero issues, asi que sin
    /// esta comprobacion un token caducado se presentaria como "no hay stories"
    /// y el usuario buscaria el fallo en el sitio equivocado.
    pub fn verify_credentials(&self) -> Result<Account, JiraError> {
        let url = format!("{}{}{}", self.base, API_BASE, MYSELF_PATH);
        let req = self
            .agent
            .get(&url)
            .header("Authorization", self.auth.expose())
            .header("Accept", "application/json");

        let mut resp = self.send(req, &url, "")?;
        resp.body_mut()
            .read_json::<Account>()
            .map_err(|e| JiraError::BadResponse {
                url: url.clone(),
                source: e.to_string(),
            })
    }

    /// Comprueba que el proyecto existe y devuelve su identidad real.
    ///
    /// Hay que llamarlo ANTES de listar: ver el comentario de
    /// `PROJECT_SEARCH_PATH`. Una busqueda sobre un proyecto inexistente
    /// devuelve 200 y cero issues, indistinguible de un proyecto vacio, asi que
    /// sin esta comprobacion una errata en el config.toml se presentaria como
    /// "0 stories" y mandaria al usuario a buscar el fallo donde no esta.
    ///
    /// Acepta lo mismo que JQL: la clave (`RM`) o el nombre (`revolucionmusic`).
    pub fn resolve_project(&self, project_key: &str) -> Result<Project, JiraError> {
        let url = format!("{}{}{}", self.base, API_BASE, PROJECT_SEARCH_PATH);
        let req = self
            .agent
            .get(&url)
            .header("Authorization", self.auth.expose())
            .header("Accept", "application/json")
            .query("query", project_key)
            .query("maxResults", PAGE_SIZE);

        let mut resp = self.send(req, &url, project_key)?;
        let page: ProjectPage =
            resp.body_mut()
                .read_json::<ProjectPage>()
                .map_err(|e| JiraError::BadResponse {
                    url: url.clone(),
                    source: e.to_string(),
                })?;

        // `query` hace coincidencia PARCIAL: buscar "vortextual" devuelve el
        // proyecto "vortextual.com". Aceptar cualquier resultado convertiria una
        // clave truncada en un acierto silencioso sobre otro proyecto, que es
        // justo el fallo que este metodo existe para evitar. Exigimos igualdad
        // exacta con la clave o con el nombre.
        page.values
            .into_iter()
            .find(|p| {
                p.key.eq_ignore_ascii_case(project_key)
                    || p.name
                        .as_deref()
                        .is_some_and(|n| n.eq_ignore_ascii_case(project_key))
            })
            .ok_or_else(|| JiraError::ProjectNotFound {
                project: project_key.to_string(),
            })
    }

    /// Todas las stories de un proyecto.
    ///
    /// En T07 "story" es TODO issue del proyecto, sin filtrar por tipo ni por
    /// estado: que cuenta como story es decision de producto y pertenece a la
    /// vista. Aqui solo se trae el dato.
    ///
    /// Opera sobre UN proyecto y propaga su error; tolerar el fallo de un
    /// proyecto y seguir con el siguiente es decision del llamante.
    pub fn list_stories(&self, project_key: &str) -> Result<Vec<Story>, JiraError> {
        let jql = format!("project = {} ORDER BY created DESC", quote_jql(project_key));
        let url = format!("{}{}{}", self.base, API_BASE, SEARCH_PATH);

        let mut stories = Vec::new();
        let mut next: Option<String> = None;

        for _ in 0..MAX_PAGES {
            let page = self.search_page(&url, &jql, next.as_deref(), project_key)?;
            stories.extend(page.issues.into_iter().map(Story::from));
            match page.next_page_token {
                // Jira manda el token incluso en la ultima pagina de algunas
                // versiones; `is_last` es la senal fiable de que hemos acabado.
                Some(t) if !page.is_last.unwrap_or(false) => next = Some(t),
                _ => return Ok(stories),
            }
        }

        // Llegar aqui significa que Jira sigue ofreciendo paginas. Devolvemos
        // lo reunido en vez de fallar: una lista larga truncada sigue siendo
        // util, y el corte esta documentado en MAX_PAGES.
        Ok(stories)
    }

    /// Una pagina de resultados. Aislado para que `list_stories` solo hable de
    /// paginacion y no de HTTP.
    fn search_page(
        &self,
        url: &str,
        jql: &str,
        page_token: Option<&str>,
        project_key: &str,
    ) -> Result<SearchPage, JiraError> {
        let mut req = self
            .agent
            .get(url)
            .header("Authorization", self.auth.expose())
            .header("Accept", "application/json")
            .query("jql", jql)
            .query("fields", SEARCH_FIELDS)
            .query("maxResults", PAGE_SIZE);
        if let Some(t) = page_token {
            req = req.query("nextPageToken", t);
        }

        let mut resp = self.send(req, url, project_key)?;
        resp.body_mut()
            .read_json::<SearchPage>()
            .map_err(|e| JiraError::BadResponse {
                url: url.to_string(),
                source: e.to_string(),
            })
    }

    /// Lanza la peticion y traduce el resultado a `JiraError`.
    ///
    /// Concentrar aqui la lectura de codigos de estado evita que cada metodo
    /// de dominio reinvente (y olvide) alguno. `project_key` solo se usa para
    /// dar contexto en los errores de proyecto; vacio cuando no aplica.
    fn send(
        &self,
        req: ureq::RequestBuilder<ureq::typestate::WithoutBody>,
        url: &str,
        project_key: &str,
    ) -> Result<ureq::http::Response<ureq::Body>, JiraError> {
        let mut resp = match req.call() {
            Ok(r) => r,
            Err(e) => {
                return Err(JiraError::Network {
                    url: url.to_string(),
                    // `e` describe el fallo de transporte (DNS, TLS, timeout);
                    // no lleva credenciales porque estas viajan en la cabecera,
                    // que ureq no incluye en el mensaje de error.
                    source: e.to_string(),
                })
            }
        };

        let status = resp.status().as_u16();
        if (200..300).contains(&status) {
            return Ok(resp);
        }

        if status == 401 || status == 403 {
            return Err(JiraError::Unauthorized {
                status,
                url: url.to_string(),
            });
        }

        // Un 404 sobre un endpoint de proyecto es la respuesta limpia a "esa
        // clave no existe". NO se intenta deducir lo mismo del cuerpo de un 400
        // de `/search/jql`: MEDIDO contra el Jira real, una busqueda sobre un
        // proyecto inexistente devuelve 200 con la lista vacia, no un 400, asi
        // que esa deduccion era codigo muerto que aparentaba cubrir el caso.
        // Quien discrimina de verdad es `resolve_project`.
        if status == 404 && !project_key.is_empty() {
            return Err(JiraError::ProjectNotFound {
                project: project_key.to_string(),
            });
        }

        let body = resp.body_mut().read_to_string().unwrap_or_default();

        Err(JiraError::Http {
            status,
            url: url.to_string(),
            body: explain_error_body(&body),
        })
    }
}

/// Cuanto de un mensaje de error de Jira cabe en el terminal sin inundarlo.
const MAX_ERROR_BODY: usize = 300;

/// Traduce el cuerpo de una respuesta de error a algo que se pueda leer.
///
/// Si la url apunta a un sitio que responde pero no es un Jira (un servidor web
/// cualquiera, un portal de login corporativo), el cuerpo es una pagina HTML
/// entera. Volcar 300 caracteres de `<!doctype html>` no dice nada al usuario y
/// esconde el diagnostico util, que es que la url esta mal. Solo se muestra el
/// cuerpo cuando de verdad es el JSON de error de Jira.
fn explain_error_body(body: &str) -> String {
    if body.trim().is_empty() {
        return String::new();
    }
    match serde_json::from_str::<ErrorBody>(body) {
        Ok(e) => {
            let mut parts = e.error_messages;
            parts.extend(e.errors.into_values());
            if parts.is_empty() {
                // JSON valido y sin campos de error de Jira: puede ser la API
                // de otro producto. Sigue siendo mas util que un volcado.
                return NOT_A_JIRA.to_string();
            }
            truncate(&parts.join("; "), MAX_ERROR_BODY)
        }
        Err(_) => NOT_A_JIRA.to_string(),
    }
}

/// Lo que se dice cuando la url responde pero no habla como un Jira.
const NOT_A_JIRA: &str =
    "that URL responded, but it does not look like a Jira site. Check [jira].url";

/// Forma del error de la API de Jira. `errors` es un mapa campo -> motivo.
#[derive(Debug, Deserialize)]
struct ErrorBody {
    #[serde(rename = "errorMessages", default)]
    error_messages: Vec<String>,
    #[serde(default)]
    errors: std::collections::BTreeMap<String, String>,
}

/// La cuenta con la que estamos autenticados. Solo los campos que mostramos.
#[derive(Debug, Clone, Deserialize)]
pub struct Account {
    #[serde(rename = "displayName", default)]
    pub display_name: Option<String>,
    #[serde(rename = "emailAddress", default)]
    pub email: Option<String>,
}

/// Un proyecto tal y como lo identificamos. Solo los campos que mostramos.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Project {
    /// La clave real (`RM`), que puede no ser lo que hay en el config.toml: el
    /// usuario mapea nombres (`revolucionmusic`) y Jira los resuelve.
    pub key: String,
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ProjectPage {
    #[serde(default)]
    values: Vec<Project>,
}

/// Solo los campos que usamos. La respuesta real de Jira trae decenas mas y
/// cambia entre versiones; `serde` ignora lo que no declaramos, asi que un
/// campo nuevo no rompe nada.
#[derive(Debug, Deserialize)]
struct SearchPage {
    #[serde(default)]
    issues: Vec<Issue>,
    #[serde(rename = "nextPageToken")]
    next_page_token: Option<String>,
    #[serde(rename = "isLast")]
    is_last: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct Issue {
    key: String,
    #[serde(default)]
    fields: Fields,
}

#[derive(Debug, Default, Deserialize)]
struct Fields {
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    status: Option<Status>,
}

#[derive(Debug, Deserialize)]
struct Status {
    #[serde(default)]
    name: Option<String>,
    #[serde(rename = "statusCategory", default)]
    category: Option<StatusCategory>,
}

#[derive(Debug, Deserialize)]
struct StatusCategory {
    #[serde(default)]
    key: Option<String>,
}

impl From<Issue> for Story {
    fn from(i: Issue) -> Story {
        let status = i.fields.status;
        Story {
            key: i.key,
            // Un issue sin summary es raro pero posible (permisos de campo).
            // Degradamos con un texto visible en vez de fallar la lista entera.
            summary: i.fields.summary.unwrap_or_else(|| "(no summary)".into()),
            status: status
                .as_ref()
                .and_then(|s| s.name.clone())
                .unwrap_or_else(|| "(unknown)".into()),
            // Sin categoria nos quedamos con la cadena vacia, que no casa con
            // ninguna categoria conocida. Es deliberado: quien decide si un
            // estado es terminal preferira mostrar la story a esconderla.
            status_category: status
                .and_then(|s| s.category)
                .and_then(|c| c.key)
                .unwrap_or_default(),
        }
    }
}

/// Entrecomilla una clave de proyecto para meterla en un JQL.
///
/// Sin esto, una clave con punto (`vortextual.com`, que el usuario tiene en su
/// config) rompe la sintaxis del JQL. Las comillas dobles internas se escapan
/// para que nadie pueda cerrar la cadena y colar clausulas propias.
fn quote_jql(key: &str) -> String {
    format!("\"{}\"", key.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Recorta un cuerpo de error para que no inunde el terminal.
///
/// Corta por frontera de caracter: los mensajes de Jira pueden venir en
/// castellano y partir un multibyte entraria en panico.
fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.trim().to_string();
    }
    let cut: String = s.chars().take(max).collect();
    format!("{}...", cut.trim())
}

/// Base64 estandar (RFC 4648) con relleno.
///
/// A mano y no con una crate: son veinte lineas, y la regla del proyecto es
/// que lo que cabe en la stdlib no trae dependencia. La unica excepcion
/// acordada era el cliente HTTP.
fn base64(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        // Empaquetamos el grupo en 24 bits; los bytes que falten quedan a cero
        // y se compensan con el relleno '=' de abajo.
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;

        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[(n >> 6) as usize & 63] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[n as usize & 63] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_the_rfc_vectors() {
        // Vectores de la RFC 4648, que cubren los tres restos posibles.
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foob"), "Zm9vYg==");
        assert_eq!(base64(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn base64_encodes_a_realistic_credential_pair() {
        assert_eq!(
            base64(b"user@example.com:token123"),
            "dXNlckBleGFtcGxlLmNvbTp0b2tlbjEyMw=="
        );
    }

    #[test]
    fn base64_handles_non_ascii() {
        // El email puede llevar acentos; codificamos bytes, no caracteres.
        assert_eq!(base64("ñ".as_bytes()), "w7E=");
    }

    #[test]
    fn an_html_error_body_is_not_dumped() {
        let html = format!(
            "<!doctype html><html lang=\"en\"><head><title>Not Jira</title></head><body>{}</body></html>",
            "x".repeat(500)
        );
        let out = explain_error_body(&html);
        assert_eq!(out, NOT_A_JIRA);
        assert!(!out.contains("doctype"), "the HTML leaked: {}", out);
    }

    #[test]
    fn a_jira_error_body_is_shown() {
        let raw = r#"{"errorMessages":["Issue does not exist"],"errors":{}}"#;
        assert_eq!(explain_error_body(raw), "Issue does not exist");
    }

    #[test]
    fn field_errors_are_shown_too() {
        let raw = r#"{"errorMessages":[],"errors":{"project":"project is required"}}"#;
        assert_eq!(explain_error_body(raw), "project is required");
    }

    #[test]
    fn json_that_is_not_a_jira_error_is_not_dumped() {
        assert_eq!(explain_error_body(r#"{"status":"nope"}"#), NOT_A_JIRA);
    }

    #[test]
    fn an_empty_error_body_stays_empty() {
        assert_eq!(explain_error_body("   "), "");
    }

    #[test]
    fn project_keys_with_dots_are_quoted() {
        assert_eq!(quote_jql("vortextual.com"), "\"vortextual.com\"");
    }

    #[test]
    fn quoting_neutralises_embedded_quotes() {
        let q = quote_jql("a\" OR project = b");
        assert_eq!(q, "\"a\\\" OR project = b\"");
    }

    #[test]
    fn truncate_does_not_split_multibyte() {
        let s = "ñ".repeat(500);
        let t = truncate(&s, 10);
        assert!(t.ends_with("..."));
        assert_eq!(t.chars().filter(|c| *c == 'ñ').count(), 10);
    }

    #[test]
    fn only_the_used_fields_are_deserialised() {
        // Forma real (recortada) de una respuesta de Jira, con campos de sobra
        // que tenemos que ignorar sin fallar.
        let raw = r#"{
            "isLast": true,
            "issues": [
                {
                    "id": "10001",
                    "key": "RM-1",
                    "self": "https://x.atlassian.net/rest/api/3/issue/10001",
                    "expand": "operations,versionedRepresentations",
                    "fields": {
                        "summary": "Arreglar el reproductor",
                        "status": {
                            "name": "To Do",
                            "id": "10000",
                            "statusCategory": { "key": "new", "name": "New" }
                        },
                        "description": { "type": "doc", "version": 1, "content": [] },
                        "customfield_10001": null
                    }
                }
            ]
        }"#;
        let page: SearchPage = serde_json::from_str(raw).expect("must deserialise");
        assert_eq!(page.is_last, Some(true));
        let stories: Vec<Story> = page.issues.into_iter().map(Story::from).collect();
        assert_eq!(
            stories,
            vec![Story {
                key: "RM-1".into(),
                summary: "Arreglar el reproductor".into(),
                status: "To Do".into(),
                status_category: "new".into(),
            }]
        );
    }

    /// Reproduce el criterio de `resolve_project` sobre una respuesta ya
    /// deserializada, que es la parte con logica; el HTTP se prueba ejecutando.
    fn pick<'a>(page: &'a ProjectPage, query: &str) -> Option<&'a Project> {
        page.values.iter().find(|p| {
            p.key.eq_ignore_ascii_case(query)
                || p.name
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(query))
        })
    }

    /// Forma real (recortada) de `/project/search`, medida contra el Jira real.
    fn project_page() -> ProjectPage {
        let raw = r#"{
            "isLast": true,
            "total": 1,
            "values": [
                {
                    "id": "10003",
                    "key": "RM",
                    "name": "revolucionmusic",
                    "projectTypeKey": "software",
                    "simplified": true
                }
            ]
        }"#;
        serde_json::from_str(raw).expect("must deserialise")
    }

    #[test]
    fn a_project_resolves_by_its_name() {
        // El config.toml del usuario mapea nombres, no claves: "revolucionmusic"
        // tiene que resolver al proyecto cuya clave real es "RM".
        let page = project_page();
        let p = pick(&page, "revolucionmusic").expect("must resolve");
        assert_eq!(p.key, "RM");
    }

    #[test]
    fn a_project_resolves_by_its_key() {
        let page = project_page();
        let p = pick(&page, "RM").expect("must resolve");
        assert_eq!(p.key, "RM");
    }

    #[test]
    fn a_partial_match_is_not_accepted() {
        // Jira hace coincidencia parcial: "vortextual" devuelve "vortextual.com".
        // Aceptarlo convertiria una clave truncada en un acierto silencioso
        // sobre otro proyecto, que es justo lo que hay que evitar.
        let page = project_page();
        assert!(pick(&page, "revolucion").is_none());
        assert!(pick(&page, "R").is_none());
    }

    #[test]
    fn a_missing_project_does_not_resolve() {
        let empty: ProjectPage =
            serde_json::from_str(r#"{"values": []}"#).expect("must deserialise");
        assert!(pick(&empty, "PROYECTOQUENOEXISTE").is_none());
    }

    #[test]
    fn an_empty_project_yields_no_stories() {
        let raw = r#"{"isLast": true, "issues": []}"#;
        let page: SearchPage = serde_json::from_str(raw).expect("must deserialise");
        assert!(page.issues.is_empty());
    }

    #[test]
    fn missing_optional_fields_degrade_instead_of_failing() {
        let raw = r#"{"issues": [{"key": "RM-2", "fields": {}}]}"#;
        let page: SearchPage = serde_json::from_str(raw).expect("must deserialise");
        let s = Story::from(page.issues.into_iter().next().expect("one issue"));
        assert_eq!(s.key, "RM-2");
        assert_eq!(s.summary, "(no summary)");
        assert_eq!(s.status, "(unknown)");
        assert_eq!(s.status_category, "");
    }

    #[test]
    fn a_status_without_category_degrades_to_empty() {
        // Un estado sin `statusCategory` no debe perder el nombre: se sigue
        // pudiendo mostrar y agrupar, que es por nombre.
        let raw = r#"{"issues": [{"key": "VT-3", "fields": {"status": {"name": "Blocked"}}}]}"#;
        let page: SearchPage = serde_json::from_str(raw).expect("must deserialise");
        let s = Story::from(page.issues.into_iter().next().expect("one issue"));
        assert_eq!(s.status, "Blocked");
        assert_eq!(s.status_category, "");
    }

    #[test]
    fn the_status_category_is_read_from_the_nested_object() {
        let raw = r#"{"issues": [{"key": "RM-7", "fields": {
            "summary": "Cerrar el sprint",
            "status": {"name": "Done", "statusCategory": {"key": "done", "name": "Done"}}
        }}]}"#;
        let page: SearchPage = serde_json::from_str(raw).expect("must deserialise");
        let s = Story::from(page.issues.into_iter().next().expect("one issue"));
        assert_eq!(s.status, "Done");
        assert_eq!(s.status_category, "done");
    }
}
