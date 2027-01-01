//! What is compiled, and how. This file is part of the inputs' hash.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{fs, thread};

use super::source::Sources;
use crate::Error;

/// Everything that is built, without `lib` and `.so`.
pub const LIBRARIES: [&str; 5] = ["repeater", "sensor", "room", "companion", "stockfn"];

const COMMON: &[&str] = &[
    "-O1",
    "-g",
    "-fPIC",
    "-w",
    "-funsigned-char",              // as on the ESP32
    "-ffp-contract=off",            // the same rounding on every processor
    "-ftrivial-auto-var-init=zero", // makes runs repeatable
    "-fvisibility=hidden",
];

const CXX: &[&str] = &[
    "-std=c++17",
    "-fvisibility-inlines-hidden",
    "-include",
    "stddef.h",
];

const SANITIZE: &[&str] = &[
    "-fsanitize=address,undefined",
    "-fno-sanitize=shift-base", // ed25519 shifts negative numbers, which every compiler here allows
    "-fno-sanitize=vptr",       // needs type information that stock's unused classes lack
    "-fno-omit-frame-pointer",
];

/// Stock's own defaults from its platformio.ini, for an ESP32 board.
const STOCK: &[&str] = &[
    "-DESP32",
    "-DESP32_PLATFORM",
    "-DARDUINO=200",
    "-DNDEBUG",
    "-DLORA_FREQ=869.618",
    "-DLORA_BW=62.5",
    "-DLORA_SF=8",
    "-DLORA_TX_POWER=10",
    "-DMAX_LORA_TX_POWER=22",
    "-DENABLE_ADVERT_ON_BOOT=1",
    "-DENABLE_PRIVATE_KEY_IMPORT=1",
    "-DENABLE_PRIVATE_KEY_EXPORT=1",
    "-DADVERT_LAT=0.0",
    "-DADVERT_LON=0.0",
    "-DMAX_NEIGHBOURS=50",
    "-DARDUINOJSON_ENABLE_PROGMEM=0",
    "-DARDUINOJSON_ENABLE_ARDUINO_STRING=0",
];

/// The real RadioLib, without Arduino: it then talks to the "hardware" through one class.
const RADIOLIB: &[&str] = &[
    "-DRADIOLIB_STATIC_ONLY=1",
    "-DRADIOLIB_GODMODE=1",
    "-UARDUINO",
];

const HELPERS: &[&str] = &[
    "AdvertDataHelpers",
    "ArduinoSerialInterface",
    "BaseChatMesh",
    "ClientACL",
    "CommonCLI",
    "CommonGpsPrefs", // from v1.19.0
    "CommonRadioPrefs",
    "ConfigSerializer",
    "DynamicConfigSerializer",
    "IdentityStore",
    "RegionMap",
    "StaticPoolPacketManager",
    "TransportKeyStore",
    "TxtDataHelpers",
    "radiolib/RadioLibWrappers",
];

struct Program {
    library: &'static str,
    example: &'static str,
    defines: &'static [&'static str],
    /// Files of the shim compiled with this program's settings.
    shim: &'static [&'static str],
    /// The helper that one of them replaces.
    without: Option<&'static str>,
}

const NODE: &[&str] = &["access", "stock_node", "runtime", "memory", "chip_airtime"];

const PROGRAMS: [Program; 5] = [
    Program {
        library: "repeater",
        example: "simple_repeater",
        defines: &[
            "-DADVERT_NAME=\"Repeater\"",
            "-DADMIN_PASSWORD=\"password\"",
        ],
        shim: NODE,
        without: None,
    },
    Program {
        library: "sensor",
        example: "simple_sensor",
        defines: &["-DADVERT_NAME=\"Sensor\"", "-DADMIN_PASSWORD=\"password\""],
        shim: NODE,
        without: None,
    },
    Program {
        library: "room",
        example: "simple_room_server",
        defines: &[
            "-DADVERT_NAME=\"Room\"",
            "-DADMIN_PASSWORD=\"password\"",
            "-DROOM_PASSWORD=\"hello\"",
        ],
        shim: NODE,
        without: None,
    },
    Program {
        library: "companion",
        example: "companion_radio",
        defines: &[
            "-DMAX_CONTACTS=350",
            "-DMAX_GROUP_CHANNELS=40",
            "-DENABLE_USB_INTERFACE",
            "-DOFFLINE_QUEUE_SIZE=256",
        ],
        shim: NODE,
        without: None,
    },
    Program {
        library: "stockfn",
        example: "simple_repeater",
        defines: &[
            "-DADVERT_NAME=\"Repeater\"",
            "-DADMIN_PASSWORD=\"password\"",
            "-DMAX_GROUP_CHANNELS=4",
        ],
        shim: &[
            "functions",
            "cli_functions",
            "radio_functions",
            "runtime",
            "memory",
            "chip_airtime",
        ],
        without: Some("CommonCLI"),
    },
];

fn cxx() -> OsString {
    std::env::var_os("CXX").unwrap_or_else(|| "c++".into())
}

fn cc() -> OsString {
    std::env::var_os("CC").unwrap_or_else(|| "cc".into())
}

pub fn compiler_name() -> Result<String, Error> {
    let shown = format!("{} --version", cxx().to_string_lossy());
    let output = Command::new(cxx()).arg("--version").output();
    let output =
        output.map_err(|e| Error::Command(shown, format!("{e}. A C++ compiler is needed.")))?;
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned())
}

/// What must be loaded before the test program, for the variable that `build-stock` names.
pub fn sanitizer_runtime() -> Result<String, Error> {
    let names: &[&str] = if cfg!(target_os = "macos") {
        &["libclang_rt.asan_osx_dynamic.dylib"]
    } else {
        // The sanitizer looks for the C++ library's functions as soon as it starts.
        &["libasan.so", "libstdc++.so"]
    };
    let mut paths = Vec::new();
    for name in names {
        let flag = format!("-print-file-name={name}");
        let output = Command::new(cxx()).arg(&flag).output();
        let output = output.map_err(|e| Error::Command(flag, e.to_string()))?;
        paths.push(String::from_utf8_lossy(&output.stdout).trim().to_owned());
    }
    Ok(paths.join(":"))
}

struct Job {
    source: PathBuf,
    object: PathBuf,
    args: Vec<OsString>,
}

struct Recipe<'a> {
    sources: &'a Sources,
    shim: &'a Path,
    out: &'a Path,
    base: Vec<OsString>,
    jobs: Vec<Job>,
}

pub fn run(sources: &Sources, shim: &Path, out: &Path, sanitize: bool) -> Result<(), Error> {
    let mut base: Vec<OsString> = COMMON.iter().map(OsString::from).collect();
    // Debug information and messages must not depend on where the project is.
    let target = super::target_dir();
    base.push(prefix_map(&target, "target"));
    base.push(prefix_map(shim, "shim"));
    if sanitize {
        base.extend(SANITIZE.iter().map(OsString::from));
    }

    let mut recipe = Recipe {
        sources,
        shim,
        out,
        base,
        jobs: Vec::new(),
    };
    let shared = recipe.shared()?;
    let radiolib = recipe.radiolib()?;
    let mut programs = Vec::new();
    for program in &PROGRAMS {
        programs.push((program, recipe.program(program)?));
    }
    compile_all(&recipe.jobs)?;

    let archive = out.join("libradiolib.a");
    call(
        "ar",
        Command::new("ar").arg("rcs").arg(&archive).args(&radiolib),
    )?;
    for (program, objects) in programs {
        let mut link = Command::new(cxx());
        link.arg("-shared")
            .arg("-o")
            .arg(out.join(format!("lib{}.so", program.library)));
        link.args(objects).args(&shared).arg(&archive);
        if cfg!(target_os = "macos") {
            link.arg("-Wl,-exported_symbol,_sn_*");
        } else {
            let mut exports = OsString::from("-Wl,--version-script=");
            exports.push(shim.join("exports.map"));
            link.arg(exports)
                .args(["-Wl,-z,defs", "-Wl,-Bsymbolic", "-fno-gnu-unique"]);
        }
        if sanitize {
            link.arg("-fsanitize=address,undefined");
        }
        call(&format!("linking {}", program.library), &mut link)?;
    }
    fs::remove_dir_all(out.join("obj")).map_err(|e| Error::Io(out.join("obj"), e))?;
    fs::remove_file(&archive).map_err(|e| Error::Io(archive, e))
}

fn prefix_map(from: &Path, to: &str) -> OsString {
    let mut flag = OsString::from("-ffile-prefix-map=");
    flag.push(from);
    flag.push("=");
    flag.push(to);
    flag
}

impl Recipe<'_> {
    fn add(&mut self, group: &str, source: PathBuf, args: Vec<OsString>) -> PathBuf {
        let name = source.file_stem().unwrap_or_default().to_string_lossy();
        let object = self.out.join("obj").join(group).join(format!("{name}.o"));
        self.jobs.push(Job {
            source,
            object: object.clone(),
            args,
        });
        object
    }

    fn crypto(&self) -> Result<PathBuf, Error> {
        Ok(self.sources.library("crypto")?.join("libraries/Crypto"))
    }

    fn cxx_args(&self, defines: &[&[&str]], includes: &[PathBuf]) -> Vec<OsString> {
        let mut args = self.base.clone();
        args.extend(
            CXX.iter()
                .chain(defines.iter().copied().flatten())
                .map(OsString::from),
        );
        for dir in includes {
            args.push("-I".into());
            args.push(dir.into());
        }
        args
    }

    /// The shim comes first, so that its headers stand in for the Arduino core's.
    fn stock_includes(&self) -> Result<Vec<PathBuf>, Error> {
        let mesh = &self.sources.meshcore;
        Ok(vec![
            self.shim.to_owned(),
            mesh.join("src"),
            mesh.join("lib/ed25519"),
            self.crypto()?,
            self.sources.library("cayennelpp")?.join("src"),
            self.sources.library("rtclib")?.join("src"),
            self.sources.library("arduinojson")?.join("src"),
            self.sources.library("base64")?.join("src"),
        ])
    }

    /// Objects that do not depend on the program.
    fn shared(&mut self) -> Result<Vec<PathBuf>, Error> {
        let mut objects = Vec::new();
        for file in files_in(&self.sources.meshcore.join("lib/ed25519"), "c")? {
            objects.push(self.add("ed25519", file, self.base.clone()));
        }
        let includes = self.stock_includes()?;
        // Without ARDUINO and ESP32, the Crypto library uses its portable code.
        let portable = self.cxx_args(&[], &includes);
        let names = [
            "AES128",
            "AESCommon",
            "BigNumberUtil",
            "BlockCipher",
            "Crypto",
            "Curve25519",
            "Ed25519",
            "Hash",
            "SHA256",
            "SHA512",
        ];
        for name in names {
            let file = self.crypto()?.join(format!("{name}.cpp"));
            objects.push(self.add("crypto", file, portable.clone()));
        }
        objects.push(self.add("shim", self.shim.join("crypto_rng.cpp"), portable));

        let args = self.cxx_args(&[STOCK], &includes);
        let lpp = self
            .sources
            .library("cayennelpp")?
            .join("src/CayenneLPP.cpp");
        objects.push(self.add("lib", lpp, args.clone()));
        let rtc = self.sources.library("rtclib")?.join("src/RTClib.cpp");
        objects.push(self.add("lib", rtc, args));
        Ok(objects)
    }

    fn radiolib(&mut self) -> Result<Vec<PathBuf>, Error> {
        let src = self.sources.library("radiolib")?.join("src");
        let args = self.cxx_args(&[RADIOLIB], std::slice::from_ref(&src));
        let mut files = vec![src.join("Hal.cpp"), src.join("Module.cpp")];
        files.push(src.join("protocols/PhysicalLayer/PhysicalLayer.cpp"));
        files.extend(files_in(&src.join("modules/SX126x"), "cpp")?);
        files.extend(files_in(&src.join("utils"), "cpp")?);
        Ok(files
            .into_iter()
            .map(|file| self.add("radiolib", file, args.clone()))
            .collect())
    }

    fn program(&mut self, program: &Program) -> Result<Vec<PathBuf>, Error> {
        let mesh = self.sources.meshcore.clone();
        let example = mesh.join("examples").join(program.example);
        let mut includes = self.stock_includes()?;
        includes.push(example.clone());
        let args = self.cxx_args(&[STOCK, program.defines], &includes);

        let mut objects = Vec::new();
        for file in files_in(&mesh.join("src"), "cpp")? {
            objects.push(self.add(&format!("{}/src", program.library), file, args.clone()));
        }
        for name in HELPERS {
            let file = mesh.join("src/helpers").join(format!("{name}.cpp"));
            // Not every version has every helper. A missing one that is needed fails to link.
            if program.without != Some(name) && file.exists() {
                objects.push(self.add(&format!("{}/helpers", program.library), file, args.clone()));
            }
        }
        for file in files_in(&example, "cpp")? {
            // main.cpp is included by access.cpp, and UITask.cpp is for displays.
            if !["main.cpp", "UITask.cpp"]
                .map(OsStr::new)
                .contains(&file.file_name().unwrap_or_default())
            {
                objects.push(self.add(&format!("{}/example", program.library), file, args.clone()));
            }
        }
        let radiolib = self.sources.library("radiolib")?.join("src");
        for name in program.shim {
            let args = match *name {
                "access" => {
                    let mut args = args.clone();
                    let mut main = OsString::from("-DSTOCK_MAIN=<");
                    main.push(example.join("main.cpp"));
                    main.push(">");
                    args.push(main);
                    args
                }
                // These see the real RadioLib in place of the shim's radio.
                "chip_airtime" | "radio_functions" => {
                    let mut includes = includes.clone();
                    includes.insert(0, radiolib.clone());
                    self.cxx_args(&[STOCK, program.defines, RADIOLIB], &includes)
                }
                _ => args.clone(),
            };
            objects.push(self.add(
                &format!("{}/shim", program.library),
                self.shim.join(format!("{name}.cpp")),
                args,
            ));
        }
        Ok(objects)
    }
}

/// Files with this extension directly in `dir`, in a fixed order.
fn files_in(dir: &Path, extension: &str) -> Result<Vec<PathBuf>, Error> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir).map_err(|e| Error::Io(dir.to_owned(), e))? {
        let path = entry.map_err(|e| Error::Io(dir.to_owned(), e))?.path();
        if path.extension() == Some(OsStr::new(extension)) {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

/// Compiles in parallel. Stops at the first error, because a library can be linked, and look finished,
/// without the program that failed to compile.
fn compile_all(jobs: &[Job]) -> Result<(), Error> {
    for job in jobs {
        let dir = job.object.parent().unwrap_or(Path::new("."));
        fs::create_dir_all(dir).map_err(|e| Error::Io(dir.to_owned(), e))?;
    }
    let next = AtomicUsize::new(0);
    let failure = Mutex::new(None);
    thread::scope(|scope| {
        for _ in 0..thread::available_parallelism().map_or(4, usize::from) {
            scope.spawn(|| {
                while let Some(job) = jobs.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let compiler = if job.source.extension() == Some(OsStr::new("c")) {
                        cc()
                    } else {
                        cxx()
                    };
                    let mut command = Command::new(compiler);
                    command
                        .args(&job.args)
                        .arg("-c")
                        .arg(&job.source)
                        .arg("-o")
                        .arg(&job.object);
                    if let Err(e) =
                        call(&format!("compiling {}", job.source.display()), &mut command)
                    {
                        next.store(jobs.len(), Ordering::Relaxed);
                        failure
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .get_or_insert(e);
                    }
                }
            });
        }
    });
    failure
        .into_inner()
        .unwrap_or_else(|p| p.into_inner())
        .map_or(Ok(()), Err)
}

fn call(what: &str, command: &mut Command) -> Result<(), Error> {
    let output = command
        .output()
        .map_err(|e| Error::Command(what.into(), format!("{command:?}: {e}")))?;
    if output.status.success() {
        return Ok(());
    }
    Err(Error::Command(
        what.into(),
        format!("{}\n{command:?}", String::from_utf8_lossy(&output.stderr)),
    ))
}
