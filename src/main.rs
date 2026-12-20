use anyhow::{bail, Result};
use lexopt::prelude::*;
use ninetales_wallpapers::config::Config;
use ninetales_wallpapers::{core, daemon, desktop, i18n, install, library, login, player, proton, steam, util};
use std::path::PathBuf;

const HELP: &str = "Ninetales Wallpapers · fondos animados para Hyprland

Uso: ninetales-wallpapers [ORDEN]

Órdenes:
  gui                     Abrir el selector gráfico (predeterminado)
  apply RUTA [opciones]   Aplicar un archivo, carpeta o proyecto de Workshop
      --backend native|proton  --output NOMBRE  --fps 15|24|30|60
      --scaling fill|fit|stretch  --sound
  pause                   Pausar o reanudar manualmente
  stop                    Volver al fondo de Caelestia
  status                  Mostrar el estado del reproductor
  scan                    Listar los fondos de Steam y las carpetas locales
  doctor                  Comprobar motores, recursos y bibliotecas
  autostart               Restaurar el último fondo al iniciar Hyprland
  login-prepare [--wallpaper RUTA] [--avatar FOTO]
                          Preparar el fondo y la foto para SDDM
  install | uninstall     Instalar o retirar la integración de usuario
  repair-desktop [--steam-only]
                          Reparar el lanzador de Steam y los iconos de Caelestia
  steam-wrapper -- %command%
                          Opción de lanzamiento de Steam
  version                 Mostrar la versión";

fn json(value: &impl serde::Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn main() {
    let code = match run() {
        Ok(code) => code,
        Err(error) => {
            eprintln!("{}", i18n::localize(&error.to_string()));
            1
        }
    };
    std::process::exit(code);
}

fn run() -> Result<i32> {
    i18n::configure(&Config::load().language);
    let mut parser = lexopt::Parser::from_env();
    let command = match parser.next()? {
        Some(Value(value)) => value.string()?,
        Some(Long("help")) | Some(Short('h')) => {
            println!("{HELP}");
            return Ok(0);
        }
        Some(Long("version")) => "version".into(),
        Some(other) => return Err(other.unexpected().into()),
        None => "gui".into(),
    };
    match command.as_str() {
        "gui" => {
            use std::os::unix::process::CommandExt;
            let gui = core::cli_binary().with_file_name("ninetales-wallpapers-gui");
            let error = std::process::Command::new(&gui).args(parser.raw_args()?).exec();
            bail!("{}: {error}", gui.display());
        }
        "daemon" => daemon::run()?,
        "player" => return player_command(parser),
        "bridge" => {
            let log = util::open_log("official-renderer.log")?;
            if let Err(error) = ninetales_wallpapers::bridge::Bridge::new(log).run(&mut |output| println!("NW_READY:{output}")) {
                println!("NW_ERROR:{error}");
                return Ok(1);
            }
        }
        "steam-supervise" => {
            if let Err(error) = steam::supervise() {
                println!("NW_ERROR:{error}");
                return Ok(1);
            }
        }
        "steam-wrapper" => {
            let mut args: Vec<String> = parser.raw_args()?.map(|a| a.to_string_lossy().into_owned()).collect();
            if args.first().map(String::as_str) == Some("--") {
                args.remove(0);
            }
            return steam::wrapper(args);
        }
        "steam-launch" => {
            let args = parser.raw_args()?.map(|a| a.to_string_lossy().into_owned()).collect();
            return Ok(desktop::steam_launch(args));
        }
        "autostart" => {
            if Config::load().autostart {
                core::ensure_daemon()?;
            }
        }
        "scan" => {
            let scan = library::scan_library(&Config::load(), &library::steam_libraries());
            json(&serde_json::json!({"wallpapers": scan.wallpapers, "errors": scan.errors}))?;
        }
        "status" => json(&core::status())?,
        "stop" => {
            core::stop()?;
            println!("{}", i18n::t("Restaurando el fondo de Caelestia."));
        }
        "pause" => {
            let paused = core::toggle_pause()?;
            println!("{}: {paused}", i18n::t("Pausa manual"));
        }
        "apply" => return apply_command(parser),
        "doctor" => {
            let config = Config::load();
            let libraries = library::steam_libraries();
            let clients = ninetales_wallpapers::hypr::json("clients").unwrap_or_default();
            let coverage: std::collections::BTreeMap<String, String> = ninetales_wallpapers::hypr::monitors()
                .iter()
                .map(|m| (m.name.clone(), format!("{:.0} %", ninetales_wallpapers::hypr::coverage(m, &clients) * 100.0)))
                .collect();
            json(&serde_json::json!({
                "version": core::VERSION,
                "steam_integration": steam::info(&libraries),
                "motor_oficial": proton::discover(&config, &libraries),
                "motor_escenas": core::renderer_path(),
                "ffmpeg": core::ffmpeg(),
                "vaapi": player::vaapi_device(),
                "assets": library::find_assets(&config, &libraries),
                "bibliotecas_steam": libraries,
                "monitores": ninetales_wallpapers::hypr::monitors().iter().map(|m| m.name.clone()).collect::<Vec<_>>(),
                "ventanas_encima": coverage,
                "estado": core::status(),
            }))?;
        }
        "login-prepare" => {
            let (mut wallpaper, mut avatar) = (None, None);
            while let Some(arg) = parser.next()? {
                match arg {
                    Long("wallpaper") => wallpaper = Some(parser.value()?.string()?),
                    Long("avatar") => avatar = Some(parser.value()?.string()?),
                    other => return Err(other.unexpected().into()),
                }
            }
            let bundle = login::prepare(wallpaper.as_deref(), avatar.as_deref())?;
            println!("{} {}", i18n::t("Paquete preparado:"), bundle.display());
            println!("{} sudo sh {}", i18n::t("Aplicar:"), steam::shell_quote(&bundle.join("install.sh").to_string_lossy()));
        }
        "install" => install::install()?,
        "uninstall" => install::uninstall()?,
        "repair-desktop" => {
            let steam_only = matches!(parser.next()?, Some(Long("steam-only")));
            install::repair_desktop(steam_only)?;
        }
        "version" => println!("ninetales-wallpapers {}", core::VERSION),
        "help" => println!("{HELP}"),
        other => bail!("Orden desconocida: {other}. Usa --help."),
    }
    Ok(0)
}

fn apply_command(mut parser: lexopt::Parser) -> Result<i32> {
    let mut path: Option<PathBuf> = None;
    let mut backend = None;
    let mut output = "*".to_string();
    let mut fps = 30u32;
    let mut scaling = "fill".to_string();
    let mut sound = false;
    while let Some(arg) = parser.next()? {
        match arg {
            Long("backend") => backend = Some(parser.value()?.string()?),
            Long("output") => output = parser.value()?.string()?,
            Long("fps") => fps = parser.value()?.parse()?,
            Long("scaling") => scaling = parser.value()?.string()?,
            Long("sound") => sound = true,
            Value(value) if path.is_none() => path = Some(value.into()),
            other => return Err(other.unexpected().into()),
        }
    }
    let Some(path) = path else { bail!("Indica la ruta del fondo.") };
    let wall = core::apply(&path, |config| {
        if let Some(backend) = backend {
            config.backend = backend;
        }
        config.output = output;
        config.fps = fps;
        config.scaling = scaling;
        config.muted = !sound;
    })?;
    println!("{} {} · {}", i18n::t("Fondo solicitado:"), wall.title, i18n::t("Comprueba su estado con ninetales-wallpapers status."));
    Ok(0)
}

fn player_command(mut parser: lexopt::Parser) -> Result<i32> {
    let config = Config::load();
    let (mut x11, mut fps) = (None, config.fps);
    while let Some(arg) = parser.next()? {
        match arg {
            Long("x11") => x11 = Some(parser.value()?.string()?),
            Long("fps") => fps = parser.value()?.parse()?,
            other => return Err(other.unexpected().into()),
        }
    }
    let options = match x11 {
        Some(display) => player::Options {
            source: player::Source::X11 { display },
            output: config.output.clone(),
            scaling: config.scaling.clone(),
            fps,
        },
        None => match player::Options::from_config(&config) {
            Ok(options) => options,
            Err(error) => {
                println!("NW_ERROR:{error}");
                return Ok(1);
            }
        },
    };
    match player::run(options) {
        Ok(code) => Ok(code),
        Err(error) => {
            println!("NW_ERROR:{error}");
            Ok(1)
        }
    }
}
