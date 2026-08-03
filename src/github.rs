//! Todo lo que sabe hablar con `gh`.
//!
//! FRONTERA: ningun otro modulo invoca `gh`, igual que `tmux.rs` es el unico
//! que invoca tmux, `worktree.rs` el unico que invoca git y `jira.rs` el unico
//! que hace HTTP.
//!
//! Git y GitHub son cosas distintas y por eso son dos modulos: empujar una rama
//! es git y lo hace `worktree.rs`; abrir un Pull Request es GitHub y lo hace
//! esto. Mezclarlos obligaria a un solo modulo a conocer las dos herramientas y
//! los dos juegos de errores.
//!
//! # Por que se pide `gh` y no la API de GitHub a mano
//!
//! El token ya esta donde `gh` lo guarda, y volver a pedirlo en el config.toml
//! seria una credencial mas que el usuario tiene que gestionar. `gh` ademas
//! resuelve solo el repo del remoto y el host (github.com o Enterprise), que a
//! mano serian dos supuestos mas que mantener.

use std::ffi::OsStr;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// El binario de GitHub. Aislado aqui porque es el supuesto sobre el entorno
/// del usuario: si algun dia se invoca de otra forma, esta es la linea.
const GH_BIN: &str = "gh";

/// Tope de tiempo para UNA invocacion de `gh`. Es la misma leccion que los
/// timeouts de `jira.rs` ("Sin esto `ureq` espera indefinidamente"), aplicada a
/// los procesos: `gh` habla por red y puede quedarse esperando para siempre.
///
/// MEDIDO antes de esto: con un `gh pr create` que tardaba 25 s, `drive_continuous`
/// se bloqueaba 25,02 s con la TUI CONGELADA — ni `q` respondia, porque el bucle
/// de eventos no vuelve hasta que el refresco termina. Una llamada a un proceso
/// externo sin timeout cuelga la interfaz.
///
/// 60 s y no menos: abrir un Pull Request sube la rama y habla con GitHub, y en
/// una red lenta puede tardar de verdad. Lo que se corta es el cuelgue
/// indefinido, no la espera legitima.
const GH_TIMEOUT: Duration = Duration::from_secs(60);

/// Tope de tiempo para LEER LOS REVIEWS, mas corto que el general y a proposito.
///
/// El de 60 s es el de `gh pr create`, que SUBE LA RAMA y no se puede perder: si
/// se corta, queda una operacion a medias que el usuario tiene que ir a mirar.
/// Leer los reviews es lo contrario — una lectura que no deja nada a medias, que
/// no cambia nada, y que se REINTENTA SOLA cada `app::REVIEW_POLL`. Lo unico que
/// cuesta cortarla pronto es enterarse un minuto mas tarde.
///
/// Y el bucle es SECUENCIAL: un tope largo se multiplica por el numero de stories
/// publicadas. MEDIDO con un `gh` colgado y el tope general: un poll de UNA sola
/// story se comia el tope entero con la TUI congelada, o sea que con las 6 stories
/// del limite por proyecto serian 6 MINUTOS de interfaz muerta, y sin que el
/// usuario hubiera pedido nada. Con 8 s el peor caso de esas 6 stories son 48 s, y
/// el ciclo siguiente lo vuelve a intentar.
///
/// 8 s y no menos: `gh pr view` habla por red y en una red lenta puede tardar
/// segundos de verdad. Lo que se corta es el cuelgue, no la espera legitima.
const GH_REVIEWS_TIMEOUT: Duration = Duration::from_secs(8);

/// Los dos topes, para que otro modulo pueda medir que son DISTINTOS y cual es el
/// corto. Solo tests: produccion los usa por las constantes, no por estas.
#[cfg(test)]
pub fn reviews_timeout() -> Duration {
    GH_REVIEWS_TIMEOUT
}

/// El tope de las escrituras. Ver `reviews_timeout`.
#[cfg(test)]
pub fn publish_timeout() -> Duration {
    GH_TIMEOUT
}

/// Cada cuanto se mira si el proceso ya termino. La stdlib no trae
/// `wait_timeout`, asi que se sondea: 50 ms no se notan al usuario (el refresco
/// del tablero son 2 s) y no queman CPU esperando.
const POLL: Duration = Duration::from_millis(50);

/// Como empieza una url de PR que damos por buena.
///
/// Un codigo de salida 0 NO prueba que el PR se creara: `gh pr create` imprime
/// la url en stdout, y si sale con 0 sin imprimirla no hay PR que ensenar ni
/// que comentar en Jira. Es la misma leccion que el 200-con-HTML de login que
/// hacia decir "commented" a `add_comment` sin haber escrito nada. Exigimos que
/// lo que se lee SEA una url, no cualquier cosa que el comando escupa.
const URL_SCHEME: &str = "https://";

/// El campo `state` de un review con SUBMIT que pide cambios.
///
/// Los tres nombres son los que da `gh pr view --json reviews`, y viven aqui
/// —no en `orchestrator.rs`— porque son parte del formato de `gh`, igual que
/// `NO_REMOTE_MARKS`: quien decide QUE HACER con un review no tiene por que
/// conocer como los deletrea GitHub.
const CHANGES_REQUESTED: &str = "CHANGES_REQUESTED";
/// El de un review que aprueba.
const APPROVED: &str = "APPROVED";
/// El de un review con submit que ni aprueba ni pide cambios.
const COMMENTED: &str = "COMMENTED";
/// El de una peticion de cambios que alguien DESCARTO ("Dismiss review" en
/// GitHub). Es lo que queda en el sitio del review descartado, no un estado
/// nuevo.
const DISMISSED: &str = "DISMISSED";

/// El veredicto de un review YA ENVIADO.
///
/// Es un enum y no el `&str` que da `gh` porque quien decide que hacer con un
/// review tiene que cubrir los tres casos: si fuera una cadena, olvidarse de uno
/// compilaria. Y porque un comentario suelto —el que NO dispara trabajo, que es
/// justo lo que el goal exige distinguir— no puede construir ninguno de estos:
/// `pending`, que es como `gh` marca un review sin enviar, no tiene variante.
/// El tipo hace INEXPRESABLE actuar sobre un review sin submit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Aprobado. Lo que disparara el merge (T14); aqui solo se ve.
    Approved,
    /// Pide cambios: hay trabajo nuevo que hacer.
    ChangesRequested,
    /// Enviado, pero ni aprueba ni pide cambios. Se VE y no actua.
    Commented,
    /// DESCARTADO: alguien retiro este review con "Dismiss review".
    ///
    /// Tiene variante propia y NO se descarta como un estado desconocido, al
    /// contrario que `PENDING`, y la diferencia es deliberada: `PENDING` es un
    /// review que aun no existe para nadie, mientras que `DISMISSED` es un review
    /// que EXISTIO y cuyo veredicto se ha RETIRADO. Sin variante, `parse_reviews`
    /// lo tiraba por desconocido y el ultimo review visible pasaba a ser el
    /// `CHANGES_REQUESTED` anterior: ckan devolvia la tarjeta a desarrollo y
    /// comentaba en Jira por unos cambios YA DESCARTADOS.
    ///
    /// No dispara trabajo por si mismo —descartar no es pedir nada—, pero SI
    /// cuenta como pronunciamiento: cierra lo que hubiera antes. Ver
    /// `orchestrator::read_reviews`.
    Dismissed,
}

/// Un review con submit de un Pull Request.
///
/// Solo se construye desde `parse_reviews`, y solo para los estados que son un
/// submit de verdad: un comentario suelto llega como `PENDING` y se descarta
/// alli. Que este tipo exista es lo que permite que el orchestrator no tenga que
/// acordarse de filtrarlo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Review {
    /// El identificador que GitHub le da. Es la MARCA DE AGUA: se guarda hasta
    /// donde se leyo, no los comentarios (ver `store::Store::reviews`).
    pub id: String,
    pub verdict: Verdict,
    /// Cuando se envio, tal cual lo da GitHub (ISO-8601). Ordena los reviews
    /// entre si: el ultimo que manda es el ultimo enviado, no el ultimo que el
    /// JSON liste.
    pub submitted_at: String,
}

/// El Pull Request de una rama con sus reviews, tal y como llega de una sola
/// consulta.
///
/// La url viaja CON los reviews y no se pide aparte, ni se guarda de cuando se
/// publico: es el enlace que va al comentario de Jira, y `gh pr view` la da en la
/// misma invocacion que ya estamos haciendo. Pedirla por separado seria un
/// proceso mas por story y por ciclo; guardarla en disco seria un segundo sitio
/// donde la misma verdad puede quedarse vieja.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrReviews {
    /// La url del Pull Request. Vacia si `gh` no la trajo — es un dato para un
    /// mensaje, no un valor de negocio, y quedarse sin ella no puede impedir
    /// actuar sobre un `CHANGES_REQUESTED`.
    pub url: String,
    /// Los reviews CON SUBMIT, del mas antiguo al mas nuevo.
    pub reviews: Vec<Review>,
}

/// Lo que puede salir mal al hablar con GitHub. Uno por CAUSA, porque cada uno
/// se arregla de una forma distinta y un "gh failed" a secas no le dice al
/// usuario cual de ellas le toca.
#[derive(Debug)]
pub enum GhError {
    /// No se pudo lanzar `gh` (no esta instalado, o no esta en el PATH).
    Missing { source: String },
    /// El directorio desde el que hay que ejecutar `gh` YA NO EXISTE.
    ///
    /// Variante APARTE de `Missing` y no un caso suyo, aunque el error del
    /// sistema sea el mismo `ENOENT`: el que falta no es el CLI, es el worktree.
    /// Mientras los dos compartieron variante, borrar el worktree de una story
    /// publicada —lo normal: publicar es lo ultimo que hace la sesion, el
    /// worktree ya no sirve y ocupa disco, y la propia ayuda lo sugiere— le decia
    /// al usuario "Install the GitHub CLI and make sure it is on your PATH", o
    /// sea que le mandaba a arreglar lo que no esta roto.
    ///
    /// Y su desenlace es el otro motivo, que pesa mas: esto es un fallo
    /// PERMANENTE. Un directorio que no existe no vuelve a existir por esperar,
    /// asi que reintentarlo en silencio cada ciclo es no hacer nada, para
    /// siempre. Ver `GhError::is_permanent`.
    WorktreeGone { dir: String },
    /// `gh` esta, pero no hay sesion iniciada.
    NotAuthenticated { detail: String },
    /// El repo no tiene remoto en GitHub, o `gh` no lo reconoce como tal.
    NoRemote { detail: String },
    /// `gh pr create` fallo.
    PrFailed { detail: String },
    /// `gh` salio con 0 pero no imprimio una url. Variante APARTE de
    /// `PrFailed` a proposito: un codigo de salida no prueba un efecto, y el
    /// arreglo tampoco es el mismo — aqui no hay un error de GitHub que leer,
    /// hay una salida que no trae lo que deberia traer.
    NoUrl { what: String, output: String },
    /// `gh` no contesto a tiempo y se le mato. Es su propia variante porque su
    /// desenlace es AMBIGUO —igual que `NoUrl`— y su arreglo es otro: aqui no
    /// hay salida que leer ni error de GitHub, hay una operacion que quiza se
    /// completo en el servidor despues de que dejaramos de esperar.
    TimedOut { what: String, secs: u64 },
    /// No se pudieron leer los reviews del Pull Request.
    ///
    /// Variante APARTE de `PrFailed` por el mismo criterio que separa a todas
    /// las demas: el arreglo es otro. `PrFailed` habla de un PR que no se pudo
    /// CREAR y su instruccion es reintentar; esto es una LECTURA que fallo, no
    /// deja nada a medias en GitHub y lo unico que se pierde es enterarse de un
    /// review hasta el siguiente ciclo. Su desenlace tambien es distinto: aqui la
    /// tarjeta no se toca (ver `orchestrator::read_reviews`).
    ReviewsFailed { detail: String },
    /// `gh` contesto pero su JSON no se pudo leer.
    ///
    /// Es la aplicacion de "un codigo de salida NO prueba un efecto" a esta
    /// lectura: `gh` puede salir con 0 e imprimir algo que no es el `reviews` que
    /// pedimos (una actualizacion, un aviso, otra version del esquema). Tratarlo
    /// como "no hay reviews" seria dar por bueno lo que no consta, y el efecto
    /// seria callar un `CHANGES_REQUESTED` para siempre.
    BadReviews { detail: String },
    /// Se perdio la pista de un `gh` que YA ESTABA CORRIENDO: el sondeo que
    /// pregunta si termino fallo.
    ///
    /// Variante APARTE de `Missing`, y no un lujo. Mientras compartieron
    /// variante, este caso le decia al usuario "Install the GitHub CLI and make
    /// sure it is on your PATH" —o sea, le culpaba de no tener instalado el
    /// programa QUE ACABABA DE LANZARSE y que en ese momento estaba vivo—. Un
    /// nombre no puede mentir sobre lo que paso: `gh` esta, arranco, y lo que
    /// fallo fue nuestro sondeo.
    ///
    /// Y su desenlace es el otro motivo, que pesa mas: es AMBIGUO como el de
    /// `TimedOut`. Al perder la pista se le mata, pero puede que la operacion ya
    /// hubiera llegado al servidor —un `pr create` que ya creo el PR—, asi que
    /// afirmar "PR NOT created" seria afirmar lo que no consta. Por eso entra en
    /// `pr_is_unconfirmed`, donde `Missing` no entraba: con la variante
    /// compartida, este caso se reportaba como un PR que seguro no existe.
    LostChild { what: String, source: String },
}

impl GhError {
    /// Si tras este error NO CONSTA si el Pull Request existe.
    ///
    /// Se decide con el error TIPADO y no mirando su texto, que es la regla de
    /// este repo. Son los casos en que `gh` no dejo una respuesta que
    /// interpretar: salio con 0 sin imprimir url (`NoUrl`), no contesto a tiempo
    /// (`TimedOut`), o se perdio la pista del proceso que ya estaba corriendo
    /// (`LostChild`). En los demas consta que no hay PR —`gh` fallo y lo
    /// explico—, y afirmarlo es correcto.
    ///
    /// Existe porque quien redacta el aviso necesita saber QUE PUEDE AFIRMAR: en
    /// estos desenlaces puede haber un PR huerfano en GitHub, y decir "PR NOT
    /// created" seria afirmar lo que el codigo no sabe.
    ///
    /// `LostChild` entra por lo mismo que los otros dos y es la mitad que
    /// faltaba: el proceso ARRANCO, asi que su peticion pudo llegar a GitHub
    /// antes de que dejaramos de poder preguntarle. Mientras caia en `Missing`
    /// —que NO esta aqui— ese caso se reportaba como un PR que seguro no existe.
    pub fn pr_is_unconfirmed(&self) -> bool {
        matches!(
            self,
            GhError::NoUrl { .. } | GhError::TimedOut { .. } | GhError::LostChild { .. }
        )
    }

    /// Si este error NO se va a arreglar solo por reintentar.
    ///
    /// Se decide con el error TIPADO y no mirando su texto, igual que
    /// `pr_is_unconfirmed`, y existe por la misma razon: quien redacta el aviso
    /// —y quien decide si callarse— necesita saber QUE clase de fallo tiene
    /// delante.
    ///
    /// El polling de reviews se traga sus errores a proposito, y para un fallo
    /// TRANSITORIO eso es correcto: un timeout de red o un 502 no pueden borrar
    /// la barra cada minuto sin que el usuario haya pedido nada, y el ciclo
    /// siguiente lo reintenta solo. Pero un worktree borrado no vuelve: ahi
    /// "reintentar en silencio" es lanzar un proceso por ciclo que falla siempre
    /// y no decir nada nunca, o sea el descarte silencioso con otro nombre.
    ///
    /// HOY solo `WorktreeGone` es permanente, y no es una lista provisional: los
    /// demas son de red (`TimedOut`, `ReviewsFailed`), de sesion
    /// (`NotAuthenticated`, que el usuario arregla sin tocar ckan) o de una
    /// salida que puede venir bien la proxima vez. Un `Missing` de verdad —`gh`
    /// desinstalado— tampoco entra: se arregla instalandolo, y entonces el ciclo
    /// siguiente funciona sin que ckan haya tenido que apagar nada.
    pub fn is_permanent(&self) -> bool {
        matches!(self, GhError::WorktreeGone { .. })
    }
}

impl std::fmt::Display for GhError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GhError::Missing { source } => write!(
                f,
                "cannot run gh: {}. Install the GitHub CLI and make sure it is on your PATH.",
                source
            ),
            // Instruccion propia y con LAS DOS SALIDAS, en el mismo orden y con
            // las mismas palabras que el aviso de la barra
            // (`app::polling_stopped_summary`): restaurar el directorio devuelve
            // el polling solo, y `s` tambien vale y ademas lo reconstruye. Dos
            // textos del mismo binario no pueden contradecirse sobre el mismo
            // flujo, y decir solo "the worktree is gone" describiria el sintoma
            // dejando al usuario adivinando la secuencia.
            //
            // La ruta va AL FINAL porque es el unico campo de longitud libre de
            // la linea: lo que ckan sabe y que hacer van delante y no se recortan.
            // Y aqui SI va: es el dato que dice QUE directorio restaurar.
            GhError::WorktreeGone { dir } => write!(
                f,
                "no worktree, so gh cannot run; restore it or press s to rebuild it: {}",
                dir
            ),
            GhError::NotAuthenticated { detail } => write!(
                f,
                "gh is not logged in: {}. Run gh auth login and try again.",
                detail
            ),
            GhError::NoRemote { detail } => write!(
                f,
                "gh does not see a GitHub remote for this worktree: {}. Add one with git remote add origin, or run gh repo set-default.",
                detail
            ),
            GhError::PrFailed { detail } => {
                write!(f, "gh could not create the pull request: {}", detail)
            }
            // LO ESENCIAL VA DELANTE y la salida de `gh` —el campo de longitud
            // libre— detras. MEDIDO antes de esto: el mensaje entero media 235
            // columnas para 78 de barra, asi que se perdia "Nothing proves the
            // pull request exists, so check it on GitHub before retrying" ENTERO
            // — y este es el unico desenlace en que el estado real es AMBIGUO, o
            // sea que esa frase era todo lo que el mensaje aportaba. Con la
            // salida delante, el usuario leia "PR NOT created" y ni una palabra
            // de que podia haber un PR huerfano.
            GhError::NoUrl { what, output } => write!(
                f,
                "no URL from gh {}, so no proof the PR exists: {}",
                what,
                if output.trim().is_empty() {
                    "no output at all"
                } else {
                    output.trim()
                }
            ),
            // Mismo reparto: lo que se hizo y lo que no, delante. Que la
            // operacion PUDO completarse en el servidor es lo que distingue este
            // caso de un fallo normal, y es lo que decide que hacer (mirarlo, no
            // reintentar a ciegas).
            GhError::TimedOut { what, secs } => write!(
                f,
                "gh {} did not answer in {}s and was stopped; it may have opened the PR anyway",
                what, secs
            ),
            // Ni una palabra sobre instalar nada: `gh` ESTABA corriendo. Lo que
            // paso —se perdio la pista y por eso se le paro— va delante; el error
            // del sistema, que es el campo de longitud libre, detras. Y se dice
            // que PUDO abrirse el PR con las mismas palabras que `TimedOut`,
            // porque el desenlace es el mismo de ambiguo.
            //
            // AQUI NO VA INSTRUCCION, y es deliberado, igual que en `TimedOut`.
            // Llevaba "Press p to try again" y era un defecto doble: `p` NO
            // EXISTE entre las teclas de `main.rs` —`? J K R Y c d e h j k l n q
            // r s y`— asi que mandaba pulsar una tecla muerta; y `LostChild`
            // entra en `pr_is_unconfirmed`, o sea que el veredicto que precede a
            // este texto es "PR UNCONFIRMED · check GitHub before retrying". Un
            // "try again" detras de eso CONTRADICE al veredicto, y si alguien lo
            // siguiera de verdad abriria un SEGUNDO PR sobre la misma rama, que
            // es justo lo que `pr_is_unconfirmed` existe para evitar. La
            // instruccion correcta —mirar GitHub— ya la pone el orchestrator.
            GhError::LostChild { what, source } => write!(
                f,
                "lost track of gh {} and stopped it; it may have opened the PR anyway: {}",
                what, source
            ),
            // Mismo reparto que en las demas: lo que paso y QUE HACER delante, la
            // salida de `gh` —el campo de longitud libre— detras.
            //
            // La instruccion NO es reintentar a mano: el polling vuelve solo en el
            // siguiente ciclo (`app::REVIEW_POLL`), asi que lo que el usuario tiene
            // que hacer es mirar si `gh` sigue autenticado. Decirle "retry" le
            // pediria repetir algo que ckan ya repite.
            GhError::ReviewsFailed { detail } => write!(
                f,
                "gh could not read the reviews; ckan retries next cycle, check gh auth status: {}",
                detail
            ),
            // Variante propia y con SU instruccion, no la de arriba: aqui `gh`
            // contesto, o sea que la sesion vale y mirar `gh auth status` no
            // arreglaria nada. Lo que no cuadra es el formato de su salida.
            GhError::BadReviews { detail } => write!(
                f,
                "gh answered with no readable reviews; ckan retries next cycle, check gh --version: {}",
                detail
            ),
        }
    }
}

/// La costura de procesos: por donde se invoca `gh`.
///
/// Es un struct y no un parametro suelto en cada funcion porque un `program:
/// &str` que fuera de los tests SIEMPRE vale `"gh"` es una costura de test
/// filtrada a produccion. Aqui produccion construye con `new()` —que no admite
/// nombre— y solo los tests pueden apuntar a otro binario, con un constructor
/// que el compilador no deja usar fuera de ellos.
///
/// Se diseno CON UN CONSUMIDOR REAL DELANTE: todo lo que `gh` necesita pasa por
/// aqui, no una parte. La costura de estado de T18 se construyo sin consumidor
/// y cubrio cinco enganches dejando once desnudos; esta cubre los tres unicos
/// que hay (`auth status`, `pr view`, `pr create`) porque son los del unico
/// consumidor que existe.
///
/// NO cubre `git` ni `tmux`: aquellos siguen invocando su binario directamente.
/// Extenderla ahi es trabajo aparte, anotado en T20.
pub struct Gh {
    /// `OsString` y no `String` porque en los tests es una RUTA a un `gh` de
    /// mentira, y una ruta no tiene por que ser UTF-8 valido. Convertirla con
    /// `to_string_lossy` la corromperia en silencio.
    program: std::ffi::OsString,
    /// El tope de tiempo de UNA invocacion. Solo los tests lo bajan: esperar los
    /// `GH_TIMEOUT` de verdad haria una suite de minutos, y un test que tarda un
    /// minuto no se ejecuta.
    ///
    /// Va detras de `cfg(test)` —igual que `at()` y `unusable()`— para que
    /// produccion no pueda ni escribirlo: un tope configurable que fuera de los
    /// tests SIEMPRE vale `GH_TIMEOUT` seria una costura de test filtrada.
    #[cfg(test)]
    timeout: Duration,
    /// SOLO TESTS: un reaper que se lleva el hijo recien lanzado, para poder
    /// EJECUTAR el brazo `Err` de `run()` en vez de solo construir su error a
    /// mano.
    ///
    /// Hace falta una costura porque la condicion —`try_wait` devolviendo
    /// `ECHILD`— no la puede fabricar el llamante desde fuera: el `Child` vive
    /// dentro de `run()` y el pid solo se conoce ahi. MEDIDO: sin esto, poner
    /// `unreachable!()` en ese brazo dejaba las 523 en verde, o sea que NINGUN
    /// test lo ejecutaba y los que decian cubrirlo eran de formato de mensaje
    /// sobre valores escritos a mano.
    ///
    /// La alternativa era `SIGCHLD` a `SIG_IGN`, que en Linux hace que el nucleo
    /// recoja solo. Se descarta a proposito: esa disposicion es DEL PROCESO
    /// ENTERO y esta suite corre 524 tests en paralelo lanzando procesos, asi
    /// que envenenaria los `Command::spawn` de los demas — un fixture que parece
    /// un fallo del codigo, que es el defecto que este proyecto ya pago diez
    /// veces. Este reaper solo espera al pid QUE SE LE DA.
    #[cfg(test)]
    reaper: Option<fn(u32)>,
}

impl Default for Gh {
    fn default() -> Gh {
        Gh::new()
    }
}

impl Gh {
    /// El `gh` del PATH, que es el unico que produccion usa.
    pub fn new() -> Gh {
        Gh {
            program: std::ffi::OsString::from(GH_BIN),
            #[cfg(test)]
            timeout: GH_TIMEOUT,
            #[cfg(test)]
            reaper: None,
        }
    }

    /// Apunta a otro binario. SOLO para los tests, que ponen un `gh` de mentira
    /// en un temporal desechable: nunca se crean PRs reales en GitHub. Va
    /// detras de `cfg(test)` para que produccion no pueda ni escribirlo.
    #[cfg(test)]
    pub fn at(program: impl Into<std::ffi::OsString>) -> Gh {
        Gh {
            program: program.into(),
            timeout: GH_TIMEOUT,
            reaper: None,
        }
    }

    /// El mismo `gh` con un tope de tiempo mas corto, para MEDIR el timeout sin
    /// esperar un minuto. Solo tests.
    #[cfg(test)]
    pub fn with_timeout(mut self, timeout: Duration) -> Gh {
        self.timeout = timeout;
        self
    }

    /// El mismo `gh` con un reaper que se lleva su hijo. Solo tests. Ver el campo
    /// `reaper`: es lo que permite EJECUTAR el brazo `Err` de `run()`.
    #[cfg(test)]
    pub fn with_reaper(mut self, reaper: fn(u32)) -> Gh {
        self.reaper = Some(reaper);
        self
    }

    /// El tope que rige esta invocacion.
    ///
    /// `want` es el que pide quien llama: `GH_TIMEOUT` para las escrituras y
    /// `GH_REVIEWS_TIMEOUT` para la lectura de reviews, que se reintenta sola. En
    /// produccion sale ese, sin mas: no hay forma de construir un `Gh` con otro.
    ///
    /// En los tests el tope del `Gh` los ACOTA a los dos —nunca los alarga—, para
    /// que un test que quiere medir el corte no tenga que esperar 8 s ni 60. Que
    /// sea el minimo y no una sustitucion es lo que impide que un test alargue sin
    /// querer un tope que en produccion es corto.
    fn limit_for(&self, want: Duration) -> Duration {
        #[cfg(test)]
        {
            want.min(self.timeout)
        }
        #[cfg(not(test))]
        {
            want
        }
    }

    /// Un `gh` que no existe, para los tests que montan un `App` de Jira sin
    /// tener nada que ver con la publicacion.
    ///
    /// Es lo que hace el mal uso INEXPRESABLE, mismo criterio que el guarda de
    /// `StateDir` en T18: si esos tests llevaran `Gh::new()`, cualquiera que
    /// atravesara un `Done` sin querer llamaria al `gh` DE VERDAD del usuario y
    /// abriria un Pull Request de verdad en GitHub. Con una ruta que no existe,
    /// lo peor que puede pasar es un `Missing`, y el test que si quiere medir la
    /// publicacion tiene que pedir su `gh` de mentira a proposito.
    #[cfg(test)]
    pub fn unusable() -> Gh {
        Gh {
            program: std::ffi::OsString::from("/nonexistent/ckan-tests-never-call-real-gh"),
            timeout: GH_TIMEOUT,
            reaper: None,
        }
    }

    /// Que `gh` este instalado y con sesion iniciada.
    ///
    /// Se llama AL ARRANCAR del modo Jira y no al publicar, que es lo que el
    /// usuario pidio: enterarse antes de ponerse a trabajar, no cuando ya ha
    /// terminado la story y lo unico que queda es el paso que no puede dar.
    ///
    /// Se ejecuta desde el directorio actual: `gh auth status` habla de la
    /// sesion, que es global y no depende del repo. El remoto se comprueba
    /// despues, ya sobre el worktree.
    pub fn check_auth(&self) -> Result<(), GhError> {
        let out = self.run(Path::new("."), &["auth", "status"], GH_TIMEOUT)?;
        if out.ok {
            return Ok(());
        }
        // `gh auth status` sale != 0 cuando no hay sesion, y ahi el detalle util
        // esta en stderr. Se recorta a una linea: acaba en la barra de estado.
        Err(GhError::NotAuthenticated {
            detail: first_line(&out.combined()),
        })
    }

    /// La url del PR que ya hubiera para esa rama, si lo hay.
    ///
    /// Se PREGUNTA antes de crear, en vez de crear y deducir del texto del error
    /// que ya existia: decidir mirando la cadena de un error por dentro es
    /// fragil —cambia con la version de `gh` y con el idioma— y este repo ya
    /// decide con el error TIPADO en todos los demas sitios.
    ///
    /// `Ok(None)` es "no hay PR", que es una RESPUESTA y no un fallo: `gh pr
    /// view` sale != 0 exactamente en ese caso. Un fallo de verdad (sin remoto,
    /// sin red) tambien sale != 0, asi que no se distinguen aqui: quien llama
    /// sigue adelante y crea, y si el problema era de verdad sera `pr create`
    /// quien lo diga con su propio error. Preferimos intentar crear a abortar
    /// por una consulta que solo era una optimizacion.
    pub fn find_pr(&self, worktree: &Path, branch: &str) -> Result<Option<String>, GhError> {
        let out = self.run(
            worktree,
            &["pr", "view", branch, "--json", "url", "--jq", ".url"],
            GH_TIMEOUT,
        )?;
        if !out.ok {
            return Ok(None);
        }
        // Y aqui la misma regla que en `create_pr`: un codigo 0 no prueba que
        // haya PR. Si no imprimio una url, no hay url que reutilizar — se sigue
        // como si no existiera, que es lo unico que se puede afirmar.
        Ok(url_in(&out.stdout))
    }

    /// Crea el Pull Request y devuelve su url.
    ///
    /// Se crea LISTO y no en borrador: un draft no se puede aprobar, asi que
    /// esperar su revision seria esperar para siempre. La senal `done` de la
    /// sesion ES el visto bueno para abrirlo.
    ///
    /// La rama base se pasa YA RESUELTA por quien llama (`worktree.rs` se la
    /// pregunta al remoto): cablear `main` aqui convertiria en ley del codigo un
    /// supuesto medido en dos repos.
    ///
    /// Los argumentos van en la `argv` del proceso, sin shell por medio: ni el
    /// titulo ni el cuerpo —que llevan el summary de la story, texto libre de
    /// Jira— pueden ejecutar nada por mucho que traigan comillas o backticks.
    pub fn create_pr(
        &self,
        worktree: &Path,
        base: &str,
        head: &str,
        title: &str,
        body: &str,
    ) -> Result<String, GhError> {
        let out = self.run(
            worktree,
            &[
                "pr", "create", "--base", base, "--head", head, "--title", title, "--body", body,
            ],
            GH_TIMEOUT,
        )?;
        if !out.ok {
            let detail = first_line(&out.combined());
            // Un repo sin remoto de GitHub es un arreglo distinto de "GitHub
            // rechazo el PR", asi que es su propio error. La causa se reconoce
            // por lo unico que `gh` da aqui —su salida—, y por eso el reparto
            // vive en UN sitio (`looks_like_no_remote`) y no repartido por el
            // modulo: ver alli por que esto no contradice la regla de decidir
            // con el error tipado.
            if looks_like_no_remote(&out.combined()) {
                return Err(GhError::NoRemote { detail });
            }
            return Err(GhError::PrFailed { detail });
        }
        // El codigo de salida NO basta. `gh pr create` imprime la url del PR en
        // stdout; sin ella no hay nada que ensenar al usuario ni que escribir en
        // Jira, y anunciar "pull request opened" seria decir "hecho" sin
        // haberlo hecho.
        url_in(&out.stdout).ok_or_else(|| GhError::NoUrl {
            what: "pr create".to_string(),
            output: out.combined(),
        })
    }

    /// Los reviews CON SUBMIT del Pull Request de una rama, del mas antiguo al
    /// mas nuevo.
    ///
    /// Es la lectura que abre T13: el goal exige que no se empiece a resolver
    /// nada hasta que el revisor haya hecho SUBMIT, y `--json reviews` es lo que
    /// permite distinguirlo — un comentario suelto en progreso llega como
    /// `PENDING` y `parse_reviews` lo descarta.
    ///
    /// Se pide POR RAMA y no por numero de PR, igual que `find_pr`, porque la
    /// rama es lo que el registro de asignaciones guarda: el numero habria que
    /// deducirlo de la url del PR, que es un dato de presentacion.
    ///
    /// UN CODIGO DE SALIDA NO PRUEBA UN EFECTO, y aqui se aplica dos veces: que
    /// `gh` salga con 0 no significa que haya reviews que leer, asi que se LEE la
    /// salida y se exige que sea el JSON que se pidio. Sin eso, un `gh` que
    /// imprimiera un aviso y saliera con 0 se leeria como "nadie ha revisado" y
    /// un `CHANGES_REQUESTED` se callaria para siempre.
    ///
    /// Salir != 0 SI es un error aqui, al contrario que en `find_pr`. Alli "no
    /// hay PR" es una respuesta legitima porque se esta a punto de crearlo; aqui
    /// se pregunta por una story YA PUBLICADA, o sea que su PR existe, y tratar
    /// el fallo como "no hay reviews" seria decidir sobre la tarjeta con una
    /// ignorancia disfrazada de dato.
    /// La url viene en la MISMA consulta: es el enlace que acaba en el comentario
    /// de Jira, y pedirla aparte seria un proceso mas por story y por ciclo.
    pub fn list_reviews(&self, worktree: &Path, branch: &str) -> Result<PrReviews, GhError> {
        // Con el tope CORTO y no el general: esta lectura se reintenta sola
        // cada ciclo y corre en un bucle secuencial, asi que un tope largo se
        // multiplica por el numero de stories. Ver `GH_REVIEWS_TIMEOUT`.
        let out = self.run(
            worktree,
            &["pr", "view", branch, "--json", "reviews,url"],
            GH_REVIEWS_TIMEOUT,
        )?;
        if !out.ok {
            return Err(GhError::ReviewsFailed {
                detail: first_line(&out.combined()),
            });
        }
        parse_reviews(&out.stdout)
    }

    /// Ejecuta `gh` dentro de un directorio y devuelve su salida SIN juzgarla.
    ///
    /// Un codigo distinto de cero NO se convierte aqui en error: para `gh pr
    /// view` es una respuesta ("no hay PR") y para `gh pr create` es un fallo.
    /// Quien llama tiene el contexto para decidir cual de las dos cosas es; un
    /// fallo de un comando externo no es un valor de negocio por si solo.
    ///
    /// Lo unico que si es error aqui es no poder LANZAR el proceso: eso no
    /// depende del contexto, es que `gh` no esta.
    /// Con TOPE DE TIEMPO: `gh` habla por red y un cuelgue suyo congela la TUI
    /// entera, porque el bucle de eventos no vuelve hasta que el refresco termina.
    /// Es la regla de `jira.rs` para HTTP, aplicada a procesos.
    ///
    /// El tope lo pone quien llama y NO es el mismo para todos, a proposito: una
    /// escritura que sube la rama no se puede perder y merece los `GH_TIMEOUT`,
    /// mientras que la lectura de reviews se reintenta sola cada minuto y corre en
    /// un bucle secuencial, donde un tope largo se multiplica por el numero de
    /// stories (`GH_REVIEWS_TIMEOUT`).
    ///
    /// No se usa `output()`, que espera SIN LIMITE. Se lanza el proceso, se sondea
    /// hasta la fecha limite y, si se pasa, se le MATA y se recoge (`wait`) para
    /// no dejar un zombi. La stdlib no trae `wait_timeout` y no se anaden
    /// dependencias, asi que el sondeo es a mano.
    ///
    /// # LAS TUBERIAS SE DRENAN MIENTRAS SE SONDEA
    ///
    /// Un HILO POR TUBERIA lee `stdout` y `stderr` desde el primer instante,
    /// mientras el bucle de aqui vigila el reloj. No es un adorno: un timeout que
    /// no drena las tuberias NO PROTEGE.
    ///
    /// Aqui habia un comentario que declaraba el caso imposible —"con `gh`, que
    /// escribe una url y poco mas, ese buffer no se llena"—. Era una premisa
    /// MEDIBLE escrita sin medir, y es FALSA. MEDIDO ahora, con la version que no
    /// drenaba y un tope de 3 s:
    ///
    /// ```text
    ///  60 KB stdout -> OK        url=.../pull/9   (50 ms)
    ///  63 KB stdout -> OK        url=.../pull/9   (50 ms)
    ///  64 KB stdout -> TimedOut  (3,005 s = el tope entero)
    /// 256 KB stderr -> TimedOut  (3,005 s)
    /// ```
    ///
    /// El umbral es exactamente el buffer de tuberia de Linux, 64 KB: pasado ese
    /// punto el hijo SE BLOQUEA escribiendo y no puede terminar nunca, asi que
    /// `try_wait` no ve nada y se agota el tope. Y el desenlace era el peor
    /// posible: en la medicion el proceso YA HABIA IMPRESO UNA URL VALIDA, o sea
    /// que el PR estaba creado, y ckan esperaba el tope entero con la TUI
    /// congelada, mataba a `gh` y reportaba `PR UNCONFIRMED`.
    ///
    /// Que `gh` escriba tanto no es raro: `GH_DEBUG`/`GH_TRACE` en el entorno del
    /// usuario, un `gh` que avisa de una actualizacion, o un error de la API con
    /// un cuerpo largo. La raiz se cierra en vez de documentar la trampa.
    ///
    /// Al agotarse el tope se MATA y se SUELTAN los hilos sin unirlos, y esto
    /// tambien esta MEDIDO: `kill` mata al proceso que lanzamos pero no a sus
    /// hijos, asi que un nieto vivo mantiene abierta la tuberia y el `join`
    /// espera a que EL NIETO termine. Con `sh -c 'yes | head -c 262144; sleep
    /// 30'` y un tope de 300 ms, uniendo los hilos `run` volvia a los 30,00 s
    /// —el defecto de la TUI congelada, reintroducido por la puerta de al lado—
    /// y soltandolos vuelve en el tope. Ver el bucle.
    fn run(&self, dir: &Path, args: &[&str], limit: Duration) -> Result<Output, GhError> {
        let mut child = Command::new::<&OsStr>(self.program.as_ref())
            .current_dir(dir)
            .args(args)
            // `gh` colorea y pagina si cree que habla con una terminal. Estas
            // dos lo apagan para que la url que leemos sea la url y no venga
            // con secuencias de escape pegadas.
            .env("NO_COLOR", "1")
            .env("GH_PAGER", "cat")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| spawn_error(dir, e))?;
        // SOLO TESTS: el reaper ajeno que hace que el sondeo pierda la pista. En
        // produccion este campo no existe siquiera. Va aqui, con el hijo ya
        // lanzado y VIVO, porque eso es exactamente el caso que el brazo `Err`
        // dice tratar: un `gh` que estaba corriendo, no uno que no arranco.
        #[cfg(test)]
        if let Some(reaper) = self.reaper {
            reaper(child.id());
        }
        // Los dos hilos arrancan ANTES del bucle: si esperaran a que el proceso
        // terminase, no habria nadie vaciando la tuberia y el hijo no terminaria.
        let drain_out = child.stdout.take().map(drain);
        let drain_err = child.stderr.take().map(drain);
        // Recoge lo leido y espera al hilo. Una tuberia que no se pudo leer
        // entera se degrada a lo que se llevaba: quedarse sin la salida no puede
        // costar un panico dentro del refresco, y el `combined()` de los mensajes
        // ya tolera que una de las dos venga vacia.
        let collect = |h: Option<std::thread::JoinHandle<Vec<u8>>>| -> String {
            h.map(|h| h.join().unwrap_or_default())
                .map(|b| String::from_utf8_lossy(&b).into_owned())
                .unwrap_or_default()
        };
        let limit = self.limit_for(limit);
        let deadline = Instant::now() + limit;
        loop {
            match child.try_wait() {
                // Termino por su cuenta. Aqui SI se unen los hilos: la salida es
                // el valor que el llamante viene a buscar —la url del PR sale de
                // ella— y descartarla dejaria a `create_pr` sin nada que leer.
                //
                // El `join` de este brazo es el unico que espera, y lo hace
                // porque el proceso ya termino: lo que queda en la tuberia son
                // los bytes que ya escribio. El brazo del tope de tiempo es
                // deliberadamente distinto y alli se explica por que.
                Ok(Some(status)) => {
                    return Ok(Output {
                        ok: status.success(),
                        stdout: collect(drain_out),
                        stderr: collect(drain_err),
                    });
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        // Se le mata y se recoge: un `kill` sin `wait` deja un
                        // zombi hasta que ckan termine.
                        let _ = child.kill();
                        let _ = child.wait();

                        // Y AQUI NO SE UNEN LOS HILOS. Parece lo limpio y es
                        // justo lo que reintroduce el defecto: `kill` mata al
                        // proceso que lanzamos, pero NO a sus hijos, y un nieto
                        // vivo mantiene abierto el extremo de escritura de la
                        // tuberia. MEDIDO con `sh -c 'yes | head -c 262144;
                        // sleep 30'` y un tope de 300 ms: uniendolos `run`
                        // tardaba 30,005 s en volver —el sleep entero, con la TUI
                        // congelada— y soltandolos 301 ms, o sea el tope.
                        //
                        // Se sueltan: cada hilo solo tiene el extremo de lectura
                        // y su buffer, y termina en cuanto el ultimo escritor
                        // cierre. Esperar a que eso pase es exactamente lo que el
                        // tope de tiempo existe para no hacer.
                        drop(drain_out);
                        drop(drain_err);
                        return Err(GhError::TimedOut {
                            what: args.join(" "),
                            secs: limit.as_secs(),
                        });
                    }
                    std::thread::sleep(POLL);
                }
                // No se puede ni preguntar por el hijo. Degradar con sentido, en
                // vez de entrar en panico dentro del refresco — pero DICIENDO LO
                // QUE PASO.
                //
                // Esto era un `GhError::Missing`, o sea "cannot run gh: ...
                // Install the GitHub CLI and make sure it is on your PATH", y era
                // un aviso que MIENTE dos veces: `gh` esta instalado —acabamos de
                // lanzarlo y estaba vivo cuando se le mato— y ademas el PR pudo
                // haberse creado ya, asi que darlo por no creado afirma lo que no
                // consta. Un nombre no puede mentir sobre su efecto, y aqui el
                // efecto es que perdimos la pista de un proceso que corria. Ver
                // `GhError::LostChild`, que ademas entra en `pr_is_unconfirmed`.
                //
                // Y NO se reanuda el sondeo: `try_wait` usa `WNOHANG`, y una
                // llamada que no BLOQUEA no puede devolver `EINTR`. MEDIDO contra
                // el syscall crudo con una tormenta de senales viva —456.464
                // senales entregadas durante el bucle, contadas por el propio
                // manejador—: `waitpid` BLOQUEANTE dio EINTR en 30.258 de 30.259
                // llamadas y `waitpid(WNOHANG)` en 0 de 239.385. Reanudar aqui
                // seria codigo muerto vendido como un arreglo. Ver el barrido
                // entero en el doc de `jira::Uninterrupted`.
                Err(e) => {
                    // Este `kill`+`wait` NO SE PUEDE ATAR POR SU EFECTO, y queda
                    // dicho para que nadie vuelva a buscarle un test que no puede
                    // existir. MEDIDO: para llegar aqui `try_wait` tiene que haber
                    // dado `ECHILD`, y eso solo pasa si OTRO ya se llevo al hijo
                    // —matarlo no basta: un hijo VIVO no da `ECHILD`, y uno parado
                    // con `SIGSTOP` tampoco, porque `waitpid(WUNTRACED)` informa
                    // del cambio de estado pero no lo saca de la tabla—. O sea que
                    // cuando se ejecuta esta linea el proceso YA no esta: el `kill`
                    // devuelve `ESRCH` y `/proc/<pid>` ya no existe. Comprobado con
                    // la sonda: reaper que mata y recoge, luego `kill` -> -1
                    // (`ESRCH`) y `/proc` ausente.
                    //
                    // Se quedan por ser lo correcto si el brazo se alcanzara por
                    // otro `ECHILD` futuro, y porque cuestan nada. Lo que SI esta
                    // atado es el brazo entero —ver
                    // `losing_track_of_a_running_gh_does_not_blame_the_users_install`,
                    // que lo EJECUTA— y el `kill`+`wait` del tope de tiempo, que
                    // ese si tiene efecto observable y su test lo mide por `/proc`.
                    let _ = child.kill();
                    let _ = child.wait();
                    // Sin unirlos, por el mismo motivo que en el tope de tiempo.
                    drop(drain_out);
                    drop(drain_err);
                    return Err(lost_child(args, &e));
                }
            }
        }
    }
}

/// El error de haber perdido la pista de un `gh` QUE YA ESTABA CORRIENDO.
///
/// Es una funcion y no un literal dentro del brazo `Err` para que el test ate
/// ESTA construccion —la de produccion— y no una copia suya: con el `GhError`
/// escrito a mano en el test, devolver aqui el `Missing` de antes seguia pasando
/// la suite entera. MEDIDO como mutacion superviviente antes de extraerla.
fn lost_child(args: &[&str], e: &std::io::Error) -> GhError {
    GhError::LostChild {
        what: args.join(" "),
        source: e.to_string(),
    }
}

/// Por que no se pudo LANZAR `gh`: porque no esta, o porque el directorio desde
/// el que habia que lanzarlo ya no existe.
///
/// Los dos llegan aqui con el MISMO `ErrorKind::NotFound` —`.current_dir()` de
/// un directorio borrado da `ENOENT`, igual que un ejecutable que no esta en el
/// PATH— y hasta con el mismo texto ("No such file or directory"). Distinguirlos
/// mirando la cadena por dentro seria justo lo que este repo no hace; se
/// distinguen PREGUNTANDO POR EL DIRECTORIO, que es el dato que decide.
///
/// Se pregunta SOLO cuando el lanzamiento ya fallo, no antes de cada invocacion:
/// en el camino bueno el `stat` no aporta nada, y comprobar-y-luego-usar tampoco
/// cierra la carrera —el directorio puede desaparecer entre las dos—. Aqui el
/// fallo ya ocurrio y lo unico que queda por decidir es COMO se llama.
///
/// Si el directorio SI existe, el que falta es `gh`: se devuelve `Missing`, que
/// es lo que era antes y sigue siendo correcto ahi.
fn spawn_error(dir: &Path, e: std::io::Error) -> GhError {
    if !dir.is_dir() {
        return GhError::WorktreeGone {
            dir: dir.display().to_string(),
        };
    }
    GhError::Missing {
        source: e.to_string(),
    }
}

/// Vacia una tuberia del hijo en un hilo, hasta EOF.
///
/// Existe para que `run` pueda vigilar el reloj SIN dejar de leer: mientras
/// nadie lea, el hijo se bloquea al llenar el buffer de la tuberia (64 KB en
/// Linux, MEDIDO) y no puede terminar nunca. Es la mitad que le faltaba al
/// timeout para proteger de verdad.
///
/// Lee en BYTES y no en `String`: la conversion a UTF-8 es cosa de `run`, y
/// hacerla aqui obligaria a decidir en el hilo que hacer con una salida que no
/// lo sea. Un fallo de lectura devuelve lo que se llevara leido en vez de
/// propagarse: la salida de `gh` es un mensaje para el usuario, no un valor de
/// negocio, y quedarse sin ella no puede tumbar un refresco.
fn drain(mut pipe: impl std::io::Read + Send + 'static) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf);
        buf
    })
}

/// Lo que devolvio el proceso, sin interpretar.
struct Output {
    ok: bool,
    stdout: String,
    stderr: String,
}

impl Output {
    /// Las dos salidas juntas, para los mensajes: `gh` reparte la explicacion
    /// entre stdout y stderr segun el subcomando, y quedarse con una sola
    /// perderia justo la que traia el motivo.
    fn combined(&self) -> String {
        let mut s = self.stdout.trim().to_string();
        let err = self.stderr.trim();
        if !err.is_empty() {
            if !s.is_empty() {
                s.push(' ');
            }
            s.push_str(err);
        }
        s
    }
}

/// La primera linea util de una salida, recortada.
///
/// El detalle acaba en la barra de estado, que son 78 columnas de UNA linea sin
/// wrap: un volcado de varias lineas se veria a medias y sin decir que se corto.
fn first_line(raw: &str) -> String {
    raw.lines()
        .map(|l| l.trim())
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .to_string()
}

/// La primera url que aparezca en una salida, si es que hay alguna.
///
/// Se busca la url y no se coge la salida entera porque `gh` puede imprimir
/// avisos antes de ella ("Warning: 3 uncommitted changes"), y guardar eso como
/// "la url del PR" pondria un aviso en el comentario de Jira.
fn url_in(raw: &str) -> Option<String> {
    raw.split_whitespace()
        .find(|w| w.starts_with(URL_SCHEME) && w.len() > URL_SCHEME.len())
        .map(|w| w.to_string())
}

/// Los reviews CON SUBMIT que trae el JSON de `gh pr view --json reviews`,
/// ordenados del mas antiguo al mas nuevo.
///
/// Va aparte de `list_reviews` a proposito: es toda la logica que puede
/// equivocarse (encontrar el JSON entre el ruido, distinguir un submit de un
/// borrador, mapear los estados) y asi se prueba entera SIN lanzar procesos.
/// Mismo criterio que `plan_downloads` en el orchestrator.
///
/// # Que se descarta, y por que
///
/// Un review sin `state` conocido NO ENTRA. GitHub marca los comentarios en
/// progreso como `PENDING`, y ese es exactamente el caso que el goal manda
/// distinguir: "no se empieza a resolver nada hasta que el revisor haya hecho
/// submit". Se descarta por lo que ES —un estado que no reconocemos— y no por
/// una lista negra: un estado nuevo de GitHub tampoco puede disparar trabajo.
///
/// Un review sin `id` tampoco entra, y no es defensivo por gusto: el id ES la
/// marca de agua. Sin el no hay forma de saber si ya se proceso, asi que
/// actuarlo significaria volver a moverlo la tarjeta en cada ciclo — el defecto
/// que la idempotencia existe para impedir.
///
/// # Por que se busca el `{` en vez de parsear la salida entera
///
/// Por lo mismo que `url_in` no se queda con la salida entera: `gh` puede
/// imprimir avisos antes del JSON (una actualizacion disponible, un
/// `Warning:`), y `serde_json` los rechazaria enteros. MEDIDO en el doc-comment
/// de `run`: que `gh` escriba de mas no es raro.
fn parse_reviews(raw: &str) -> Result<PrReviews, GhError> {
    let Some(start) = raw.find('{') else {
        let seen = first_line(raw);
        return Err(GhError::BadReviews {
            detail: if seen.is_empty() {
                "no output at all".to_string()
            } else {
                seen
            },
        });
    };
    let v: serde_json::Value =
        serde_json::from_str(&raw[start..]).map_err(|e| GhError::BadReviews {
            detail: e.to_string(),
        })?;
    // El campo tiene que ESTAR y ser una lista. Que falte no es "no hay
    // reviews": es que esto no es la respuesta que pedimos, y darlo por vacio
    // callaria un `CHANGES_REQUESTED`.
    let items = v.get("reviews").and_then(|r| r.as_array()).ok_or_else(|| {
        GhError::BadReviews {
            detail: "no reviews field in the JSON".to_string(),
        }
    })?;
    // La url NO se exige, al reves que `reviews`: es un dato para el mensaje y su
    // ausencia no impide decidir sobre la tarjeta. `reviews` si se exige porque
    // sin el no hay respuesta que interpretar.
    let url = v
        .get("url")
        .and_then(|u| u.as_str())
        .unwrap_or_default()
        .to_string();
    let mut reviews: Vec<Review> = items
        .iter()
        .filter_map(|r| {
            let verdict = match r.get("state").and_then(|s| s.as_str())? {
                APPROVED => Verdict::Approved,
                CHANGES_REQUESTED => Verdict::ChangesRequested,
                COMMENTED => Verdict::Commented,
                // ENTRA, y no como estado desconocido: un review descartado tiene
                // que poder RETIRAR el veredicto anterior. Tirarlo aqui hacia que
                // el ultimo review visible fuera el `CHANGES_REQUESTED` que se
                // acababa de descartar. Ver `Verdict::Dismissed`.
                DISMISSED => Verdict::Dismissed,
                // `PENDING` y cualquier estado que GitHub anada. Sin submit no
                // hay trabajo que disparar. `DISMISSED` esta arriba a proposito:
                // no es un estado futuro que GitHub invente, es un evento que
                // RETIRA lo anterior, y la regla de "un estado que no reconocemos
                // no dispara trabajo" sigue intacta para todo lo demas.
                _ => return None,
            };
            Some(Review {
                id: r.get("id").and_then(|i| i.as_str())?.to_string(),
                verdict,
                submitted_at: r
                    .get("submittedAt")
                    .and_then(|s| s.as_str())
                    .unwrap_or_default()
                    .to_string(),
            })
        })
        .collect();
    // Del mas antiguo al mas nuevo, por FECHA y no por el orden del JSON: quien
    // decide que hacer se queda con el ULTIMO, y "ultimo" tiene que significar
    // el enviado mas tarde. El formato de GitHub es ISO-8601 en UTC, que ordena
    // igual como texto que como fecha; `sort_by` es estable, asi que dos reviews
    // con la misma marca conservan el orden en que GitHub los dio.
    reviews.sort_by(|a, b| a.submitted_at.cmp(&b.submitted_at));
    Ok(PrReviews { url, reviews })
}

/// Lo que dice `gh` cuando el worktree no tiene un remoto de GitHub.
///
/// SUPUESTO FRAGIL, aislado aqui a proposito: `gh` no da codigos de salida
/// distintos por causa —todos los fallos salen con 1—, asi que su salida es lo
/// UNICO que hay para separar "no hay remoto" de "GitHub rechazo el PR". Esto no
/// contradice la regla de decidir con el error tipado: la regla habla de no
/// mirar por dentro un error que YA viene tipado, y aqui el tipo se CREA en este
/// punto. Lo que la regla protege se conserva —quien llama recibe `NoRemote` o
/// `PrFailed` y decide con el tipo, no con la cadena— y la fragilidad se queda
/// dentro de este modulo, en una constante que se retoca en una linea.
const NO_REMOTE_MARKS: &[&str] = &[
    "none of the git remotes configured for this repository",
    "no git remotes found",
    "not a git repository",
];

fn looks_like_no_remote(raw: &str) -> bool {
    let low = raw.to_lowercase();
    NO_REMOTE_MARKS.iter().any(|m| low.contains(m))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// Un `gh` de mentira en un temporal desechable. NUNCA se llama al `gh` de
    /// verdad desde los tests: crearia Pull Requests reales en GitHub.
    ///
    /// `body` es el cuerpo del script sin el shebang.
    ///
    /// Un `gh` de mentira, ESCRITO UNA SOLA VEZ para toda la suite.
    ///
    /// Escribirlo en cada llamada era un FLAKY MEDIDO, y el motivo merece
    /// quedar escrito porque no es evidente: `cargo test` corre en varios
    /// hilos, y cuando uno tiene un fichero abierto para escritura mientras
    /// otro hace `fork`+`exec`, el hijo HEREDA ese descriptor. Si lo que ese
    /// hijo ejecuta es justo ese fichero, el kernel devuelve ETXTBSY ("Text
    /// file busy"). MEDIDO: los tests de este modulo fallaban una de cada dos
    /// ejecuciones en paralelo —y ninguna a solas—, con un `Missing` que se
    /// disfrazaba del error real que el test buscaba. Nombres unicos no
    /// bastaban, ni escribir-y-renombrar: la ventana la abre CUALQUIER escritura
    /// concurrente con CUALQUIER exec.
    ///
    /// Un flaky es peor que ningun test, y esconderlo con `--test-threads=1` no
    /// lo arregla: solo lo tapa, y de paso serializa la suite entera.
    ///
    /// Con todos los scripts escritos ANTES de que se ejecute el primero, ya no
    /// hay escrituras que solapar con ningun exec. El `OnceLock` garantiza que
    /// la creacion pasa una vez y entera, la mire el hilo que la mire.
    ///
    /// Cada `body` nuevo hay que darlo de alta en `FAKE_GH`. Es a proposito: si
    /// se pudiera escribir uno al vuelo, el flaky volveria por la puerta de
    /// atras. La funcion entra en panico ante un nombre no registrado en vez de
    /// devolver una ruta que no existe, que se leeria como `Missing` y volveria
    /// a disfrazar el fallo.
    fn fake_gh(name: &str) -> PathBuf {
        static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        let dir = DIR.get_or_init(|| {
            // Los scripts viven mientras dure el proceso —los ejecutan tests que
            // corren en cualquier momento—, asi que este `Scratch` se filtra a
            // proposito con `into_kept`: recogerlo aqui borraria los scripts en
            // cuanto saliera el `get_or_init`. Lo que impide que se acumule NO es
            // su `Drop` sino que cuelga de la raiz del proceso, que el arranque
            // siguiente barre entera.
            let dir = crate::testtmp::Scratch::new("gh-tests").into_kept();
            let _ = std::fs::create_dir_all(&dir);
            for (n, body) in FAKE_GH {
                let path = dir.join(n);
                let _ = std::fs::write(&path, format!("#!/bin/sh\n{}\n", body));
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ =
                        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755));
                }
            }
            dir
        });
        assert!(
            FAKE_GH.iter().any(|(n, _)| *n == name),
            "{} no esta en FAKE_GH: dalo de alta alli, no lo escribas al vuelo",
            name
        );
        dir.join(name)
    }

    /// Los `gh` de mentira de este modulo, con su nombre y su cuerpo. Ver
    /// `fake_gh`: se escriben todos de golpe antes de ejecutar ninguno.
    const FAKE_GH: &[(&str, &str)] = &[
        ("gh-noauth", "echo 'You are not logged in' >&2\nexit 1"),
        ("gh-ok", "exit 0"),
        ("gh-silent", "exit 0"),
        ("gh-chatty", "echo 'Creating pull request for ...'\nexit 0"),
        (
            "gh-warn",
            "echo 'Warning: something' >&2\necho https://github.com/me/repo/pull/7\nexit 0",
        ),
        (
            "gh-noremote",
            "echo 'none of the git remotes configured for this repository point to a known GitHub host' >&2\nexit 1",
        ),
        ("gh-prfail", "echo 'pull request already exists' >&2\nexit 1"),
        ("gh-view", "echo https://github.com/me/repo/pull/3\nexit 0"),
        ("gh-view-none", "echo 'no pull requests found' >&2\nexit 1"),
        ("gh-view-empty", "exit 0"),
        // Un `gh` que se cuelga: el caso que congelaba la TUI. `sleep 30` es de
        // sobra para cualquier tope que los tests usen (milisegundos).
        //
        // `exec` y no `sleep` a secas, y es un defecto MEDIDO del propio test:
        // sin el, el `sh` se queda esperando a un NIETO (`sleep`) al que el
        // `kill` de `run` no llega —solo mata al hijo directo—, y ese nieto
        // sobrevive 30 s huerfano. Contados con `ps` tras 20 pasadas: 20 `sleep
        // 30` sueltos. `exec` sustituye al shell por el `sleep`, asi que el
        // proceso que matamos ES el que duerme y no queda nada detras.
        ("gh-hangs", "exec sleep 30"),
        // Un `gh` HABLADOR que SI termina: 256 KB por stdout y la url al final.
        // 256 KB son cuatro veces el buffer de tuberia de Linux (64 KB, MEDIDO:
        // ver el doc-comment de `run`), o sea que sin drenar mientras se sondea
        // este proceso se bloquea escribiendo y NO PUEDE TERMINAR NUNCA.
        //
        // La url va DETRAS del ruido a proposito: es donde `gh` la pone de
        // verdad, y ademas obliga a haber leido la tuberia entera para verla.
        (
            "gh-flood",
            "yes ruido | head -c 262144\necho\necho https://github.com/me/repo/pull/9\nexit 0",
        ),
        // Lo mismo por STDERR, que es la otra tuberia: `gh` reparte su
        // explicacion entre las dos y drenar solo una dejaria el defecto vivo por
        // el otro lado. MEDIDO: 256 KB por stderr tambien daban TimedOut.
        (
            "gh-flood-stderr",
            "yes ruido | head -c 262144 >&2\necho https://github.com/me/repo/pull/9\nexit 0",
        ),
        // El HABLADOR QUE ADEMAS SE CUELGA: escribe 256 KB y luego duerme. Es la
        // sonda de control del par de arriba — drenar no puede haberse comido el
        // tope de tiempo.
        (
            "gh-flood-then-hangs",
            "yes ruido | head -c 262144\necho\nexec sleep 30",
        ),
        // Un PR con tres reviews: un PENDING (un comentario suelto, SIN submit),
        // uno que aprueba y otro que pide cambios. Ordenados en el JSON al reves
        // de como se enviaron, para que un `parse_reviews` que se quedara con "el
        // ultimo del array" en vez de con el mas nuevo lo delatara.
        (
            "gh-reviews",
            "echo \"$@\" >> ../.gh-log\n\
             cat <<'JSON'\n\
             {\"url\":\"https://github.com/me/repo/pull/42\",\"reviews\":[\
             {\"id\":\"r3\",\"state\":\"CHANGES_REQUESTED\",\"submittedAt\":\"2026-01-03T10:00:00Z\"},\
             {\"id\":\"r1\",\"state\":\"APPROVED\",\"submittedAt\":\"2026-01-01T10:00:00Z\"},\
             {\"id\":\"r2\",\"state\":\"PENDING\",\"submittedAt\":null}]}\n\
             JSON",
        ),
        // Contesta con un aviso ANTES del JSON, como hace `gh` de verdad cuando
        // hay una version nueva. Sin buscar el `{`, `serde_json` lo rechazaria
        // entero y un CHANGES_REQUESTED se callaria.
        (
            "gh-reviews-chatty",
            "echo 'A new release of gh is available: 2.0.0 -> 2.1.0'\n\
             echo '{\"url\":\"https://github.com/me/repo/pull/9\",\"reviews\":[\
             {\"id\":\"r9\",\"state\":\"APPROVED\",\"submittedAt\":\"2026-02-01T10:00:00Z\"}]}'",
        ),
        // Sale con 0 y NO imprime el JSON que se le pidio. Es "un codigo de salida
        // no prueba un efecto" en esta lectura: leerlo como "no hay reviews"
        // callaria un CHANGES_REQUESTED para siempre.
        ("gh-reviews-silent", "exit 0"),
        // Sale con 0 con un JSON que no trae `reviews`.
        ("gh-reviews-noresult", "echo '{\"url\":\"https://x/1\"}'"),
        // Falla al leer: no hay PR para esa rama, o `gh` perdio la sesion.
        (
            "gh-reviews-fail",
            "echo 'no pull requests found for branch feat/rm-9' >&2\nexit 1",
        ),
        // ESCRIBE SU PID Y SE QUEDA VIVO MUCHO RATO. Lo piden los tests que
        // miden por `/proc` que el proceso quedo MUERTO: sin el pid escrito no
        // hay a quien mirar, y con un `sleep` largo la unica razon por la que
        // puede estar muerto cuando se comprueba es que `run` lo matara.
        //
        // `exec` para que el pid que ckan lanza sea el del `sleep` y no el de un
        // `sh` que lo tiene de hijo: sin el, `kill` mataria al `sh` y el `sleep`
        // seguiria vivo, y el test mediria otro proceso distinto del que mira.
        (
            "gh-writes-pid-then-hangs",
            "echo $$ > ../.gh-pid\nexec sleep 30",
        ),
    ];

    /// Un directorio desechable propio de un test, para ejecutar `gh` dentro.
    ///
    /// Cada test necesita el suyo porque el `gh` de mentira REGISTRA sus
    /// invocaciones en `../.gh-log` —relativo al directorio de ejecucion, que es
    /// lo unico estable: la suite corre en HILOS del mismo proceso, asi que una
    /// variable de entorno la verian todos los tests a la vez.
    /// Devuelve el GUARDA, no la ruta: el `.gh-log` que el `gh` de mentira
    /// escribe es HERMANO del directorio de ejecucion, asi que el guarda tiene
    /// que abarcar al padre de los dos. Con la ruta pelada el log sobrevivia al
    /// test y se iba acumulando —905 directorios medidos en disco.
    struct ScratchCwd {
        _dir: crate::testtmp::Scratch,
        cwd: PathBuf,
    }

    impl std::ops::Deref for ScratchCwd {
        type Target = std::path::Path;
        fn deref(&self) -> &std::path::Path {
            &self.cwd
        }
    }

    fn scratch_cwd(name: &str) -> ScratchCwd {
        let dir = crate::testtmp::Scratch::new("gh-cwd");
        let cwd = dir.join(name).join("wt");
        let _ = std::fs::create_dir_all(&cwd);
        ScratchCwd { _dir: dir, cwd }
    }

    /// Las invocaciones que el `gh` de mentira dejo registradas.
    ///
    /// Es lo unico que prueba que el producto llamo AL NUESTRO: un binario falso
    /// que solo contesta mide que ckan hablo con alguien, no con quien.
    fn gh_log(cwd: &std::path::Path) -> Vec<String> {
        let path = cwd.parent().unwrap_or(cwd).join(".gh-log");
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .map(|l| l.to_string())
            .collect()
    }

    #[test]
    fn a_gh_that_writes_more_than_the_pipe_buffer_still_finishes() {
        // EL DEFECTO DE LA RONDA 4, MEDIDO con la version que no drenaba y un
        // tope de 3 s:
        //
        //    60 KB stdout -> OK        url=.../pull/9  (50 ms)
        //    63 KB stdout -> OK        url=.../pull/9  (50 ms)
        //    64 KB stdout -> TimedOut  (3,005 s = el tope entero)
        //   256 KB stderr -> TimedOut  (3,005 s)
        //
        // El umbral es exactamente el buffer de tuberia de Linux. Y el desenlace
        // era el peor posible: el script YA HABIA IMPRESO UNA URL VALIDA —el PR
        // estaba creado— y ckan esperaba el tope entero con la TUI congelada,
        // mataba a `gh` y reportaba `PR UNCONFIRMED`. Un doc-comment declaraba el
        // caso imposible: era una premisa medible escrita sin medir.
        //
        // El tope se pone CORTO a proposito: asi el test no puede pasar por
        // haber esperado. Si el drenaje no ocurriera, 300 ms no llegan ni de
        // lejos para 256 KB bloqueados y esto seria un `TimedOut`.
        for name in ["gh-flood", "gh-flood-stderr"] {
            let gh = Gh::at(fake_gh(name)).with_timeout(Duration::from_millis(300));
            let t0 = Instant::now();
            let url = gh
                .create_pr(Path::new("."), "main", "feat/rm-9", "RM-9: x", "body")
                .unwrap_or_else(|e| panic!("{}: {:?}", name, e));
            assert_eq!(url, "https://github.com/me/repo/pull/9", "{}", name);
            // Y vuelve PRONTO, no rozando el tope: lo que se mide es que no hubo
            // bloqueo ninguno. El margen es generoso para no ser flaky.
            assert!(
                t0.elapsed() < Duration::from_millis(250),
                "{}: {:?}",
                name,
                t0.elapsed()
            );
        }
    }

    #[test]
    fn draining_the_pipes_does_not_cost_the_time_limit() {
        // SONDA DE CONTROL del test de arriba. Un `run` que se limitara a
        // esperar a que el hijo terminase —o que leyera sin mirar el reloj—
        // pasaria aquel y colgaria la TUI igual: es el defecto original de M2 por
        // otra puerta. Este `gh` escribe los 256 KB Y LUEGO se duerme 30 s, o sea
        // que el drenaje termina y el proceso NO.
        let gh = Gh::at(fake_gh("gh-flood-then-hangs")).with_timeout(Duration::from_millis(300));
        let t0 = Instant::now();
        let e = gh
            .create_pr(Path::new("."), "main", "feat/rm-9", "RM-9: x", "body")
            .expect_err("un gh colgado tiene que cortarse aunque haya hablado mucho");
        let waited = t0.elapsed();
        assert!(matches!(e, GhError::TimedOut { .. }), "{:?}", e);
        assert!(
            waited < Duration::from_secs(5),
            "no puede seguir esperando al proceso: {:?}",
            waited
        );
    }

    #[test]
    fn a_gh_that_hangs_is_stopped_instead_of_freezing_the_interface() {
        // EL DEFECTO, MEDIDO antes de esto: con un `gh pr create` de 25 s,
        // `drive_continuous` se bloqueaba 25,02 s con la TUI congelada — ni `q`
        // respondia, porque el bucle de eventos no vuelve hasta que el refresco
        // termina. `jira.rs` ya puso timeouts explicitos para HTTP ("Sin esto
        // `ureq` espera indefinidamente"); esta es la misma leccion en procesos.
        //
        // Se mide con un tope corto —esperar los 60 s de verdad haria un test que
        // nadie ejecuta— y se comprueba que VUELVE, y que vuelve PRONTO.
        let gh = Gh::at(fake_gh("gh-hangs")).with_timeout(Duration::from_millis(300));
        let t0 = Instant::now();
        let e = gh
            .create_pr(Path::new("."), "main", "feat/rm-9", "RM-9: x", "body")
            .expect_err("un gh colgado tiene que cortarse");
        let waited = t0.elapsed();
        assert!(matches!(e, GhError::TimedOut { .. }), "{:?}", e);
        // El margen es generoso a proposito: lo que se mide es que NO espera los
        // 30 s del script, no el valor exacto del sondeo. Un test que apretara
        // este numero seria flaky en una maquina cargada.
        assert!(
            waited < Duration::from_secs(5),
            "no puede seguir esperando al proceso: {:?}",
            waited
        );
        // Y el aviso dice QUE PASO y que el efecto NO CONSTA: puede haber un PR
        // abierto en GitHub, asi que reintentar a ciegas duplicaria el Pull
        // Request. Decir "PR NOT created" aqui seria afirmar lo que no se sabe.
        let s = e.to_string();
        assert!(s.contains("did not answer"), "{}", s);
        assert!(s.contains("may have opened the PR"), "{}", s);
        assert!(
            e.pr_is_unconfirmed(),
            "un timeout deja el desenlace ambiguo: {}",
            s
        );
    }

    #[test]
    fn losing_track_of_a_running_gh_never_blames_the_installation() {
        // EL DEFECTO: el brazo `Err` del sondeo de `run` devolvia
        // `GhError::Missing`, o sea "cannot run gh: ... Install the GitHub CLI
        // and make sure it is on your PATH". Ese aviso MIENTE dos veces sobre lo
        // que acababa de pasar: `gh` esta instalado —se acababa de lanzar y
        // estaba VIVO cuando se le mato— y ademas el PR pudo haberse creado ya.
        // Al usuario se le mandaba a instalar lo que ya tenia mientras su PR
        // quedaba huerfano en GitHub.
        // LA FUNCION DE PRODUCCION, la misma que compone el brazo `Err` del
        // sondeo de `run`. Con un `GhError::LostChild` escrito a mano aqui, este
        // test no ataria nada: volver a poner `Missing` alli lo dejaba verde.
        //
        // `ECHILD` (os error 10) no es un errno inventado: es EL QUE SALE de
        // verdad. MEDIDO con una sonda que se lleva el hijo con otro `waitpid`
        // antes de que `try_wait` pregunte —que es como este brazo dispara en la
        // practica—: `try_wait tras reaper -> Err(Uncategorized, os Some(10))`.
        let e = lost_child(
            &["pr", "create", "--fill"],
            &std::io::Error::from_raw_os_error(10),
        );
        let s = e.to_string();
        // NI UNA PALABRA sobre instalar ni sobre el PATH.
        assert!(
            !s.contains("Install"),
            "gh estaba corriendo: no se le puede mandar a instalarlo: {}",
            s
        );
        assert!(!s.contains("PATH"), "{}", s);
        // Lo que SI: que se perdio la pista y que el PR PUEDE existir.
        assert!(s.contains("lost track of gh"), "{}", s);
        assert!(s.contains("may have opened the PR"), "{}", s);
        // Y NINGUNA instruccion de reintentar. Llevaba "Press p to try again",
        // que fallaba dos veces: `p` no es ninguna de las teclas de `main.rs`, y
        // este error entra en `pr_is_unconfirmed`, cuyo veredicto —"check GitHub
        // before retrying"— dice lo CONTRARIO. Reintentar a ciegas aqui abre un
        // segundo PR. Se ata la CLASE, no el literal viejo: cualquier "press
        // <tecla>" o "try again" que vuelva a colarse en este texto lo rompe.
        assert!(
            !s.to_lowercase().contains("press "),
            "no se nombra ninguna tecla aqui: la de antes ni existia: {}",
            s
        );
        assert!(
            !s.to_lowercase().contains("try again") && !s.to_lowercase().contains("retry"),
            "contradice al veredicto `check GitHub before retrying` que lo precede: {}",
            s
        );
        // Y el error del sistema va detras, que es el campo de longitud libre.
        assert!(s.contains("pr create --fill"), "{}", s);

        // SONDA DE CONTROL: `Missing` —el `gh` que de verdad NO esta— sigue
        // diciendo lo suyo. Sin esto, borrar la instruccion de las dos variantes
        // pasaria el test de arriba.
        let missing = GhError::Missing {
            source: "No such file or directory".into(),
        }
        .to_string();
        assert!(missing.contains("Install the GitHub CLI"), "{}", missing);
        assert!(!missing.contains("lost track"), "{}", missing);
    }

    #[test]
    fn only_the_ambiguous_failures_are_unconfirmed() {
        // SONDA DE CONTROL de `pr_is_unconfirmed`: sin ella, una version que
        // dijera que si a todo pasaria el test de arriba igual — y entonces
        // NINGUN fallo diria ya "PR NOT created", que es lo correcto en los casos
        // en que `gh` SI explico que fallo.
        assert!(GhError::NoUrl {
            what: "pr create".into(),
            output: String::new()
        }
        .pr_is_unconfirmed());
        assert!(GhError::TimedOut {
            what: "pr create".into(),
            secs: 60
        }
        .pr_is_unconfirmed());
        // Perder la pista del proceso deja el MISMO desenlace ambiguo que el
        // tope: `gh` ARRANCO, asi que su peticion pudo llegar a GitHub antes de
        // que dejaramos de poder preguntarle. Mientras esto era un `Missing`
        // —que esta abajo, y NO es ambiguo— el caso se reportaba como un PR que
        // seguro no existe.
        assert!(GhError::LostChild {
            what: "pr create".into(),
            source: "no child processes".into()
        }
        .pr_is_unconfirmed());
        // Estos tres SI constan: `gh` fallo y dijo por que.
        assert!(!GhError::PrFailed {
            detail: "boom".into()
        }
        .pr_is_unconfirmed());
        assert!(!GhError::NoRemote {
            detail: "no remotes".into()
        }
        .pr_is_unconfirmed());
        assert!(!GhError::Missing {
            source: "not found".into()
        }
        .pr_is_unconfirmed());
        // Y las DOS de leer reviews tampoco, que es la parte que hay que decidir
        // al anadirlas y no heredar por descuido: hablan de una LECTURA que fallo,
        // no de un PR que quiza se creo. Si dijeran que si, un fallo de polling
        // haria que la publicacion de al lado empezara a decir `PR UNCONFIRMED`.
        assert!(!GhError::ReviewsFailed {
            detail: "no pull requests found".into()
        }
        .pr_is_unconfirmed());
        assert!(!GhError::BadReviews {
            detail: "expected value".into()
        }
        .pr_is_unconfirmed());
    }

    #[test]
    fn a_missing_binary_is_its_own_error_and_says_what_to_install() {
        let gh = Gh::at("/no/such/gh-binary");
        let e = gh.check_auth().expect_err("no deberia encontrarse");
        assert!(matches!(e, GhError::Missing { .. }), "{:?}", e);
        let s = e.to_string();
        assert!(s.contains("GitHub CLI"), "{}", s);
        assert!(s.contains("PATH"), "{}", s);
    }

    #[test]
    fn not_being_logged_in_is_not_the_same_as_not_being_installed() {
        // Los dos arreglos son distintos —instalar contra `gh auth login`— y por
        // eso son dos variantes. Con una sola, el mensaje mandaria a instalar
        // algo que ya esta.
        let gh = Gh::at(fake_gh("gh-noauth"));
        let e = gh.check_auth().expect_err("deberia fallar la sesion");
        assert!(matches!(e, GhError::NotAuthenticated { .. }), "{:?}", e);
        assert!(e.to_string().contains("gh auth login"), "{}", e);
    }

    #[test]
    fn an_authenticated_gh_passes_the_check() {
        // SONDA DE CONTROL de la prueba negativa de arriba: sin esto, un
        // `check_auth` que fallara SIEMPRE pasaria aquel test igual.
        let gh = Gh::at(fake_gh("gh-ok"));
        assert!(gh.check_auth().is_ok());
    }

    #[test]
    fn an_exit_code_of_zero_without_a_url_is_not_a_pull_request() {
        // La leccion del 200-con-HTML, en su version de procesos: `add_comment`
        // decia "commented" ante una pagina de login porque miraba el codigo y
        // no el cuerpo. Un `gh` que sale con 0 sin imprimir la url no ha creado
        // ningun PR que podamos ensenar ni comentar en Jira.
        let gh = Gh::at(fake_gh("gh-silent"));
        let e = gh
            .create_pr(Path::new("."), "main", "feat/rm-9", "RM-9: x", "body")
            .expect_err("sin url no hay PR");
        assert!(matches!(e, GhError::NoUrl { .. }), "{:?}", e);
        let s = e.to_string();
        assert!(s.contains("no proof the PR exists"), "{}", s);

        // Y algo que no es una url tampoco cuenta: leer "Creating pull
        // request..." como si fuera la url la meteria en el comentario de Jira.
        let gh = Gh::at(fake_gh("gh-chatty"));
        let e = gh
            .create_pr(Path::new("."), "main", "feat/rm-9", "RM-9: x", "body")
            .expect_err("eso no es una url");
        assert!(matches!(e, GhError::NoUrl { .. }), "{:?}", e);
    }

    #[test]
    fn the_url_is_read_even_when_gh_prints_warnings_first() {
        // SONDA DE CONTROL del test de arriba: si `create_pr` fallara siempre,
        // aquel pasaria sin medir nada. Y ademas mide el caso real: `gh` avisa
        // por stderr antes de imprimir la url.
        let gh = Gh::at(fake_gh("gh-warn"));
        let url = gh
            .create_pr(Path::new("."), "main", "feat/rm-9", "RM-9: x", "body")
            .expect("deberia leer la url");
        assert_eq!(url, "https://github.com/me/repo/pull/7");
    }

    #[test]
    fn a_repo_with_no_github_remote_is_its_own_error() {
        // El arreglo es otro (anadir el remoto, no mirar por que GitHub rechazo
        // el PR), asi que no puede compartir variante con `PrFailed`.
        let gh = Gh::at(fake_gh("gh-noremote"));
        let e = gh
            .create_pr(Path::new("."), "main", "feat/rm-9", "RM-9: x", "body")
            .expect_err("sin remoto no hay PR");
        assert!(matches!(e, GhError::NoRemote { .. }), "{:?}", e);

        // Un rechazo cualquiera SI es `PrFailed`: la sonda de control del
        // reparto. Sin ella, un `looks_like_no_remote` que dijera que si a todo
        // pasaria el test de arriba.
        let gh = Gh::at(fake_gh("gh-prfail"));
        let e = gh
            .create_pr(Path::new("."), "main", "feat/rm-9", "RM-9: x", "body")
            .expect_err("gh rechazo el PR");
        assert!(matches!(e, GhError::PrFailed { .. }), "{:?}", e);
    }

    #[test]
    fn an_existing_pull_request_is_found_instead_of_failing() {
        // Se PREGUNTA antes de crear, y la url se reutiliza. La alternativa
        // —crear y mirar la cadena del error para ver si ya existia— decide con
        // el texto, que es justo lo que este repo no hace.
        let gh = Gh::at(fake_gh("gh-view"));
        assert_eq!(
            gh.find_pr(Path::new("."), "feat/rm-9").ok().flatten(),
            Some("https://github.com/me/repo/pull/3".to_string())
        );
    }

    #[test]
    fn no_pull_request_is_an_answer_and_not_a_failure() {
        // `gh pr view` sale != 0 cuando no hay PR. Tratarlo como error abortaria
        // la publicacion justo en el caso normal: la primera vez.
        let gh = Gh::at(fake_gh("gh-view-none"));
        assert_eq!(gh.find_pr(Path::new("."), "feat/rm-9").ok().flatten(), None);

        // Y un 0 sin url tampoco inventa una: seguir con `Some("")` pondria una
        // url vacia en el comentario de Jira.
        let gh = Gh::at(fake_gh("gh-view-empty"));
        assert_eq!(gh.find_pr(Path::new("."), "feat/rm-9").ok().flatten(), None);
    }

    #[test]
    fn every_error_says_what_broke_and_what_to_do() {
        let e = GhError::NotAuthenticated {
            detail: "not logged in".into(),
        };
        assert!(e.to_string().contains("gh auth login"));

        let e = GhError::NoRemote {
            detail: "no remotes".into(),
        };
        assert!(e.to_string().contains("git remote add origin"));

        let e = GhError::PrFailed {
            detail: "boom".into(),
        };
        assert!(e.to_string().contains("boom"));

        let e = GhError::NoUrl {
            what: "pr create".into(),
            output: String::new(),
        };
        // Sin salida ninguna se dice eso, en vez de dejar el mensaje colgando
        // con dos puntos y nada detras.
        assert!(e.to_string().contains("no output at all"), "{}", e);

        // Y LAS DOS DE LOS REVIEWS, con instrucciones DISTINTAS: la clase, no la
        // instancia. Compartir la de arriba seria mandar a mirar `gh auth status`
        // a quien tiene un `gh` que si contesta.
        let e = GhError::ReviewsFailed {
            detail: "no pull requests found".into(),
        };
        let s = e.to_string();
        assert!(s.contains("gh auth status"), "{}", s);
        assert!(s.contains("retries next cycle"), "{}", s);

        let e = GhError::BadReviews {
            detail: "expected value".into(),
        };
        let s = e.to_string();
        assert!(s.contains("gh --version"), "{}", s);
        assert!(
            !s.contains("gh auth status"),
            "aqui gh SI contesto: mandar a mirar la sesion no arregla nada: {}",
            s
        );
    }

    // ---- LOS REVIEWS (T13) ------------------------------------------------

    #[test]
    fn a_comment_in_progress_is_not_a_submitted_review() {
        // EL CORAZON DE T13, literal del goal: "no se empieza a resolver nada
        // hasta que el revisor haya hecho submit del review (un comentario suelto
        // en progreso no dispara trabajo)". GitHub marca esos como `PENDING`.
        //
        // Y SE COMPRUEBA QUE CKAN LLAMA AL `gh` DE MENTIRA, leyendo su log: sin
        // eso, este test pasaria igual con un `list_reviews` que no invocara nada.
        let cwd = scratch_cwd("reviews");
        assert!(
            gh_log(&cwd).is_empty(),
            "sonda de control: el log tiene que empezar vacio"
        );
        let gh = Gh::at(fake_gh("gh-reviews"));
        let pr = gh
            .list_reviews(&cwd, "feat/rm-9")
            .expect("el gh de mentira contesta un JSON valido");

        // 1. El falso se uso, y con los argumentos que se esperan.
        let log = gh_log(&cwd);
        assert_eq!(log.len(), 1, "una invocacion y una sola: {:?}", log);
        assert!(log[0].contains("pr view"), "{:?}", log);
        assert!(log[0].contains("feat/rm-9"), "{:?}", log);
        assert!(
            log[0].contains("reviews"),
            "tiene que pedir el campo reviews: {:?}",
            log
        );

        // 2. El PENDING no esta. Los otros dos si.
        assert_eq!(
            pr.reviews.len(),
            2,
            "el comentario sin submit no puede entrar: {:?}",
            pr.reviews
        );
        assert!(
            !pr.reviews.iter().any(|r| r.id == "r2"),
            "r2 es el PENDING: {:?}",
            pr.reviews
        );

        // 3. Y ordenados por FECHA DE ENVIO, no por el orden del array: el JSON
        // trae el CHANGES_REQUESTED primero y es el mas nuevo, asi que tiene que
        // salir el ultimo. Quien decide se queda con el ultimo.
        assert_eq!(pr.reviews[0].id, "r1", "{:?}", pr.reviews);
        assert_eq!(pr.reviews[1].id, "r3", "{:?}", pr.reviews);
        assert_eq!(pr.reviews[1].verdict, Verdict::ChangesRequested);
        assert_eq!(pr.reviews[0].verdict, Verdict::Approved);

        // 4. Y la url viene en la MISMA consulta: es la que va al comentario de
        // Jira, y pedirla aparte seria otro proceso por story y por ciclo.
        assert_eq!(pr.url, "https://github.com/me/repo/pull/42");
    }

    #[test]
    fn an_exit_code_of_zero_without_reviews_is_not_an_empty_review_list() {
        // "Un codigo de salida NO prueba un efecto", aplicado a esta lectura. Es
        // la MISMA leccion que `an_exit_code_of_zero_without_a_url_is_not_a_pull_
        // request`, y aqui el desenlace es peor: leerlo como "nadie ha revisado"
        // callaria un CHANGES_REQUESTED para siempre, porque la marca de agua no
        // avanza y el review nunca vuelve a mirarse con otros ojos.
        let cwd = scratch_cwd("reviews-silent");
        let gh = Gh::at(fake_gh("gh-reviews-silent"));
        let e = gh
            .list_reviews(&cwd, "feat/rm-9")
            .expect_err("un 0 sin JSON no son cero reviews");
        assert!(matches!(e, GhError::BadReviews { .. }), "{:?}", e);
        assert!(e.to_string().contains("no output at all"), "{}", e);

        // La hermana: SI hay JSON, pero sin el campo que se pidio.
        let cwd = scratch_cwd("reviews-noresult");
        let gh = Gh::at(fake_gh("gh-reviews-noresult"));
        let e = gh
            .list_reviews(&cwd, "feat/rm-9")
            .expect_err("un JSON sin `reviews` no es la respuesta que se pidio");
        assert!(matches!(e, GhError::BadReviews { .. }), "{:?}", e);
    }

    #[test]
    fn a_gh_that_talks_before_the_json_is_still_readable() {
        // SONDA DE CONTROL del test de arriba: sin ella, un `parse_reviews` que
        // fallara SIEMPRE pasaria aquel igual y ckan no leeria ningun review
        // nunca. Y mide ademas el caso real: `gh` avisa de versiones nuevas antes
        // de su salida (MEDIDO en el doc-comment de `run`: que escriba de mas no
        // es raro), y `serde_json` rechazaria eso entero.
        let cwd = scratch_cwd("reviews-chatty");
        let gh = Gh::at(fake_gh("gh-reviews-chatty"));
        let pr = gh
            .list_reviews(&cwd, "feat/rm-9")
            .expect("el aviso de version no puede impedir leer el JSON");
        assert_eq!(pr.reviews.len(), 1, "{:?}", pr.reviews);
        assert_eq!(pr.reviews[0].verdict, Verdict::Approved);
        assert_eq!(pr.url, "https://github.com/me/repo/pull/9");
    }

    #[test]
    fn a_failed_read_is_its_own_error_and_never_an_empty_list() {
        // Salir != 0 SI es error aqui, al reves que en `find_pr`. Alli "no hay PR"
        // es una respuesta legitima porque se esta a punto de crearlo; aqui se
        // pregunta por una story YA PUBLICADA, o sea que su PR existe, y devolver
        // una lista vacia seria decidir sobre la tarjeta con una ignorancia
        // disfrazada de dato.
        let cwd = scratch_cwd("reviews-fail");
        let gh = Gh::at(fake_gh("gh-reviews-fail"));
        let e = gh
            .list_reviews(&cwd, "feat/rm-9")
            .expect_err("un gh que falla no son cero reviews");
        assert!(matches!(e, GhError::ReviewsFailed { .. }), "{:?}", e);
        // El detalle de `gh` viaja, para que el usuario sepa que le pasa.
        assert!(e.to_string().contains("no pull requests found"), "{}", e);
    }

    #[test]
    fn a_review_without_an_id_never_becomes_a_watermark() {
        // El id ES la marca de agua. Un review sin el no se puede recordar, asi
        // que actuarlo significaria volver a moverle la tarjeta EN CADA CICLO —
        // justo lo que la idempotencia existe para impedir. Se descarta.
        let pr = parse_reviews(
            r#"{"url":"https://x/1","reviews":[
                {"state":"CHANGES_REQUESTED","submittedAt":"2026-01-01T00:00:00Z"},
                {"id":"r7","state":"APPROVED","submittedAt":"2026-01-02T00:00:00Z"}]}"#,
        )
        .expect("el JSON es valido");
        assert_eq!(pr.reviews.len(), 1, "{:?}", pr.reviews);
        assert_eq!(pr.reviews[0].id, "r7");
    }

    #[test]
    fn a_state_github_invents_tomorrow_never_triggers_work() {
        // Se descarta por lo que ES —un estado que no reconocemos— y no por una
        // lista negra de `PENDING`. Un estado nuevo de GitHub tampoco puede
        // disparar trabajo: la regla del goal es que solo actua lo que sabemos que
        // es un submit.
        //
        // El estado de prueba era `DISMISSED`, y era el ejemplo EQUIVOCADO: no es
        // un estado que GitHub pudiera inventar manana, es uno que ya existe hoy y
        // significa algo muy concreto —alguien retiro ese review—, asi que tirarlo
        // aqui hacia que el ultimo review visible volviera a ser el
        // `CHANGES_REQUESTED` que se acababa de descartar. Ahora tiene variante
        // propia y su propio test; la regla que este mide sigue intacta para lo que
        // de verdad no conocemos.
        let pr = parse_reviews(
            r#"{"url":"https://x/1","reviews":[
                {"id":"r1","state":"SOMETHING_GITHUB_ADDS_IN_2030","submittedAt":"2026-01-01T00:00:00Z"}]}"#,
        )
        .expect("el JSON es valido");
        assert!(pr.reviews.is_empty(), "{:?}", pr.reviews);
    }

    #[test]
    fn a_dismissed_review_is_read_and_not_thrown_away_as_unknown() {
        // `DISMISSED` EXISTE en GitHub: es lo que queda cuando alguien descarta una
        // peticion de cambios. Tiene que ENTRAR —al contrario que un estado
        // desconocido— porque es lo unico que puede retirar el veredicto anterior.
        // Que actue o no lo decide `read_reviews`; aqui solo se mide que se lee.
        let pr = parse_reviews(
            r#"{"url":"https://x/1","reviews":[
                {"id":"r1","state":"CHANGES_REQUESTED","submittedAt":"2026-01-01T00:00:00Z"},
                {"id":"r2","state":"DISMISSED","submittedAt":"2026-01-02T00:00:00Z"}]}"#,
        )
        .expect("el JSON es valido");
        assert_eq!(pr.reviews.len(), 2, "{:?}", pr.reviews);
        assert_eq!(pr.reviews[1].verdict, Verdict::Dismissed);
    }

    #[test]
    fn a_review_body_that_is_not_ascii_survives_the_read() {
        // Los reviews los escriben personas, y el equipo del usuario escribe en
        // español. Un review con acentos y emoji no puede tumbar la lectura ni
        // corromper el id.
        let pr = parse_reviews(
            r#"{"url":"https://github.com/me/repo/pull/7","reviews":[
                {"id":"PRR_ñ42","state":"CHANGES_REQUESTED","submittedAt":"2026-01-01T00:00:00Z",
                 "body":"Falta la comprobación de límites 🚨 y el año está mal"}]}"#,
        )
        .expect("un cuerpo con tildes y emoji es JSON perfectamente valido");
        assert_eq!(pr.reviews.len(), 1, "{:?}", pr.reviews);
        assert_eq!(pr.reviews[0].id, "PRR_ñ42");
        assert_eq!(pr.reviews[0].verdict, Verdict::ChangesRequested);
    }
    // `waitpid` crudo, para que un HILO de este proceso pueda llevarse el hijo
    // que `run` acaba de lanzar y dejar el sondeo sin nadie a quien preguntar.
    // Se declara aqui a mano porque este proyecto no admite dependencias nuevas,
    // tampoco de desarrollo: `libc` seria una.
    //
    // `WNOHANG`, o sea "recoge si hay algo y vuelve": el reaper NO puede
    // bloquear, por lo que se explica en `reap_the_child`.
    extern "C" {
        fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
        fn kill(pid: i32, sig: i32) -> i32;
    }

    /// EL REAPER AJENO: mata el hijo que `run` acaba de lanzar y lo RECOGE, que
    /// es lo que hace que su `try_wait` reciba `ECHILD` y entre por el brazo
    /// `Err`.
    ///
    /// Es un `fn` suelto y no un cierre porque la costura de `Gh` lleva `fn(u32)`
    /// —sin estado, sin capturas—: lo que se le pide es exactamente esto.
    ///
    /// Tiene que MATAR ademas de recoger, y no es un atajo del fixture: MEDIDO,
    /// un `waitpid` que solo sondea con `WNOHANG` sin matar nunca se lleva nada
    /// —el hijo esta vivo— y `run` sale por el TOPE DE TIEMPO en vez de por el
    /// brazo `Err`, o sea que el test mediria otro camino. Y un hijo PARADO con
    /// `SIGSTOP` tampoco vale: `waitpid(WUNTRACED)` informa del cambio de estado
    /// pero NO lo saca de la tabla, y `try_wait` sigue devolviendo `Ok(None)`.
    ///
    /// Y espera SOLO a ese pid, nunca `-1`: un `waitpid(-1)` se llevaria por
    /// delante los hijos de los otros tests de la suite, que corren en paralelo
    /// lanzando procesos. Esa es tambien la razon de no tocar `SIGCHLD`, cuya
    /// disposicion es del PROCESO ENTERO.
    fn reap_and_kill_the_child(pid: u32) {
        std::thread::spawn(move || {
            // Un respiro ANTES de llevarselo: lo que el brazo `Err` trata es un
            // `gh` QUE ESTABA CORRIENDO, asi que primero tiene que correr.
            std::thread::sleep(Duration::from_millis(100));
            let mut status = 0i32;
            unsafe {
                kill(pid as i32, 15);
                waitpid(pid as i32, &mut status, 0);
            }
        });
    }

    /// Si el proceso sigue en `/proc`, y en que estado. `None` si ya no esta.
    ///
    /// Se lee el `stat` y no solo la existencia del directorio porque un ZOMBI
    /// SIGUE EN `/proc`: sin mirar el estado, un `kill` sin `wait` —justo la
    /// mutacion que estos tests tienen que matar— pasaria por "muerto".
    fn proc_state(pid: u32) -> Option<char> {
        let stat = std::fs::read_to_string(format!("/proc/{}/stat", pid)).ok()?;
        // El nombre del ejecutable va entre parentesis y puede llevar espacios,
        // asi que el estado es el primer campo DESPUES del ultimo `)`.
        let rest = stat.rsplit_once(')')?.1;
        rest.split_whitespace().next()?.chars().next()
    }

    /// El pid que el `gh` de mentira dejo escrito, esperando a que aparezca.
    ///
    /// Con espera y no de una sola lectura porque el fichero lo escribe OTRO
    /// proceso: leerlo justo al volver `run` es una carrera, y una carrera en un
    /// fixture es un flaky, que es peor que ningun test.
    fn gh_pid(cwd: &std::path::Path) -> Option<u32> {
        let path = cwd.parent().unwrap_or(cwd).join(".gh-pid");
        for _ in 0..200 {
            if let Ok(s) = std::fs::read_to_string(&path) {
                if let Ok(pid) = s.trim().parse::<u32>() {
                    return Some(pid);
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        None
    }

    #[test]
    fn losing_track_of_a_running_gh_does_not_blame_the_users_install() {
        // EL BRAZO `Err` DE `run()`, EJECUTADO DE VERDAD.
        //
        // MEDIDO antes de este test: poner `unreachable!()` en
        // `return Err(lost_child(args, &e))` dejaba las 523 en verde. O sea que
        // NINGUN test de la suite pasaba por ahi, y los que decian cubrirlo
        // construian el `GhError::LostChild` a mano y median el FORMATO DEL
        // MENSAJE, no el uso. Revertir el brazo a su `GhError::Missing` original
        // tambien pasaba — y ese es justo el defecto que esta ronda cierra:
        // decir "Install the GitHub CLI" por un `gh` que estaba VIVO, y dar por
        // no creado un PR que puede existir en GitHub.
        //
        // La condicion se fabrica con un reaper que se lleva el hijo: entonces
        // `try_wait` no tiene a quien preguntar y devuelve `ECHILD`.
        let cwd = scratch_cwd("gh-lost-child");
        let gh = Gh::at(fake_gh("gh-writes-pid-then-hangs"))
            .with_timeout(Duration::from_secs(30))
            .with_reaper(reap_and_kill_the_child);
        let e = gh
            .create_pr(&cwd, "main", "feat/rm-9", "RM-9: x", "body")
            .expect_err("perder la pista del hijo tiene que dar error");

        // 1. ES `LostChild` Y NO `Missing`. Esta es la asercion que mata la
        //    reversion al error de antes.
        assert!(
            matches!(e, GhError::LostChild { .. }),
            "un `gh` que estaba corriendo no puede volver como un `gh` que no \
             esta instalado: {:?}",
            e
        );
        // 2. Y EL TEXTO NO CULPA AL INSTALADOR. `gh` esta instalado: acabamos de
        //    lanzarlo y estaba vivo.
        let s = e.to_string();
        assert!(
            !s.contains("Install the GitHub CLI"),
            "el aviso miente sobre la causa: {}",
            s
        );
        // 3. EL DESENLACE ES AMBIGUO, que es lo que protege a T14: el PR pudo
        //    haberse creado ya, asi que darlo por no creado afirma lo que no
        //    consta.
        assert!(
            e.pr_is_unconfirmed(),
            "perder la pista deja el PR SIN CONFIRMAR: {}",
            s
        );
    }

    #[test]
    fn the_timeout_arm_leaves_no_process_behind() {
        // EL MISMO INVARIANTE EN EL BRAZO DEL TOPE DE TIEMPO. Es otro `kill` y
        // otro `wait`, asi que necesita su propio test: un barrido de UNA
        // familia de llamadas no prueba nada sobre las OTRAS.
        //
        // MEDIDO: quitando el `kill`+`wait` de este brazo las 523 seguian verdes
        // y quedaba un `sleep 30` huerfano por cada `gh` que venciera el tope.
        // Y el comentario del brazo dice literalmente que "un `kill` sin `wait`
        // deja un zombi": eso es lo que esto mantiene.
        let cwd = scratch_cwd("gh-timeout-proc");
        let gh =
            Gh::at(fake_gh("gh-writes-pid-then-hangs")).with_timeout(Duration::from_millis(300));
        let pid = {
            let cwd2 = cwd.to_path_buf();
            let h = std::thread::spawn(move || gh_pid(&cwd2));
            let e = gh
                .create_pr(&cwd, "main", "feat/rm-9", "RM-9: x", "body")
                .expect_err("un gh colgado tiene que cortarse por el tope");
            // Que salga por el TOPE y no por otro brazo: si no, este test
            // mediria un camino distinto del que dice medir.
            assert!(matches!(e, GhError::TimedOut { .. }), "{:?}", e);
            h.join().ok().flatten()
        };
        let pid = pid.expect("el `gh` de mentira tiene que dejar su pid escrito");
        assert!(pid > 1, "el pid del fixture no es plausible: {}", pid);

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut last = proc_state(pid);
        while Instant::now() < deadline {
            last = proc_state(pid);
            match last {
                None => break,
                Some(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
        assert_eq!(
            last, None,
            "el `gh` del brazo del TOPE sigue en /proc con estado {:?}: el tope \
             existe para no esperar, no para dejar el proceso suelto",
            last
        );
    }
}
