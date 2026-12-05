//! Interface text. Every language is a flat JSON file of `"key": "text"`
//! pairs; `{name}` in a text is replaced by a value at run time.
//!
//! English and Polish are built in (`locales/*.json`). More languages, or
//! fixes to the built-in ones, can be dropped into the `locales` folder in
//! the app's data folder without rebuilding: a file there named `de.json`
//! adds German, and a file named `pl.json` overrides single Polish texts.
//! Keys missing from a language fall back to English.
use serde_json::Value;
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{OnceLock, RwLock},
};

const BUILT_IN: [(&str, &str); 2] = [
    ("en", include_str!("../locales/en.json")),
    ("pl", include_str!("../locales/pl.json")),
];
pub const FALLBACK: &str = "en";

#[derive(Clone, Debug)]
pub struct Language {
    pub code: String,
    pub name: String,
    strings: BTreeMap<String, String>,
}

struct State {
    languages: Vec<Language>,
    current: usize,
}

fn built_in() -> State {
    let languages = BUILT_IN
        .iter()
        .map(|(code, text)| parse(code, text).expect("built-in language file is valid"))
        .collect::<Vec<_>>();
    let current = languages
        .iter()
        .position(|l| l.code == FALLBACK)
        .unwrap_or(0);
    State { languages, current }
}
fn state() -> &'static RwLock<State> {
    static STATE: OnceLock<RwLock<State>> = OnceLock::new();
    STATE.get_or_init(|| RwLock::new(built_in()))
}

fn parse(code: &str, text: &str) -> Result<Language, String> {
    let v: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|e| format!("{code}.json: {e}"))?;
    let map = v
        .as_object()
        .ok_or_else(|| format!("{code}.json: expected an object of \"key\": \"text\""))?;
    let mut strings = BTreeMap::new();
    for (k, v) in map {
        if let Some(s) = v.as_str() {
            strings.insert(k.clone(), s.to_owned());
        }
    }
    let name = strings
        .get("language.name")
        .cloned()
        .unwrap_or_else(|| code.to_owned());
    Ok(Language {
        code: code.to_owned(),
        name,
        strings,
    })
}

/// Loads extra language files from `<dir>/locales/*.json`. Returns one line
/// per file that could not be read, for the log.
pub fn load_folder(dir: &Path) -> Vec<String> {
    let mut problems = vec![];
    let Ok(entries) = std::fs::read_dir(dir.join("locales")) else {
        return problems;
    };
    let mut st = state().write().unwrap();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Some(code) = path.file_stem().and_then(|s| s.to_str()).map(str::to_owned) else {
            continue;
        };
        let parsed = std::fs::read_to_string(&path)
            .map_err(|e| format!("{}: {e}", path.display()))
            .and_then(|t| parse(&code, &t));
        match parsed {
            Ok(lang) => {
                if let Some(existing) = st.languages.iter_mut().find(|l| l.code == code) {
                    if lang.strings.contains_key("language.name") {
                        existing.name = lang.name.clone();
                    }
                    existing.strings.extend(lang.strings);
                } else {
                    st.languages.push(lang);
                }
            }
            Err(e) => problems.push(e),
        }
    }
    problems
}

/// Opens `<dir>/locales`, creating it with an English template to translate.
pub fn prepare_folder(dir: &Path) -> std::io::Result<std::path::PathBuf> {
    let folder = dir.join("locales");
    std::fs::create_dir_all(&folder)?;
    std::fs::write(folder.join("en.json.template"), BUILT_IN[0].1)?;
    Ok(folder)
}

/// The language the operating system uses, if a file for it exists.
pub fn system_language() -> Option<String> {
    let locale = sys_locale::get_locale()?;
    let code = locale.split(['-', '_', '.']).next()?.to_ascii_lowercase();
    let st = state().read().unwrap();
    st.languages.iter().any(|l| l.code == code).then_some(code)
}

/// Switches the language; `""` or `"system"` follows the operating system.
/// Returns the code now in use.
pub fn set(preferred: &str) -> String {
    let wanted = match preferred {
        "" | "system" => system_language().unwrap_or_else(|| FALLBACK.into()),
        code => code.to_owned(),
    };
    let mut st = state().write().unwrap();
    choose(&mut st, &wanted)
}
fn choose(st: &mut State, wanted: &str) -> String {
    let index = st
        .languages
        .iter()
        .position(|l| l.code == wanted)
        .or_else(|| st.languages.iter().position(|l| l.code == FALLBACK))
        .unwrap_or(0);
    st.current = index;
    st.languages[index].code.clone()
}

/// `(code, name)` of every language that can be chosen.
pub fn languages() -> Vec<(String, String)> {
    let st = state().read().unwrap();
    st.languages
        .iter()
        .map(|l| (l.code.clone(), l.name.clone()))
        .collect()
}

/// The text for `key` in the current language.
pub fn t(key: &str) -> String {
    lookup(&state().read().unwrap(), key)
}
fn lookup(st: &State, key: &str) -> String {
    if let Some(s) = st.languages[st.current].strings.get(key) {
        return s.clone();
    }
    st.languages
        .iter()
        .find(|l| l.code == FALLBACK)
        .and_then(|l| l.strings.get(key))
        .cloned()
        .unwrap_or_else(|| key.to_owned())
}

/// The text for `key` with each `{name}` replaced by its value.
pub fn tf(key: &str, args: &[(&str, String)]) -> String {
    fill(t(key), args)
}
fn fill(mut s: String, args: &[(&str, String)]) -> String {
    for (name, value) in args {
        s = s.replace(&format!("{{{name}}}"), value);
    }
    s
}

/// `tr!("key")` or `tr!("key", name = value, ...)`.
#[macro_export]
macro_rules! tr {
    ($key:expr) => { $crate::i18n::t($key) };
    ($key:expr, $($name:ident = $value:expr),+ $(,)?) => {
        $crate::i18n::tf($key, &[$((stringify!($name), ($value).to_string())),+])
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn keys(text: &str) -> BTreeSet<String> {
        let v: Value = serde_json::from_str(text).unwrap();
        v.as_object().unwrap().keys().cloned().collect()
    }
    fn placeholders(s: &str) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        let mut rest = s;
        while let Some(i) = rest.find('{') {
            rest = &rest[i + 1..];
            if let Some(j) = rest.find('}') {
                out.insert(rest[..j].to_owned());
                rest = &rest[j + 1..];
            }
        }
        out
    }

    #[test]
    fn built_in_languages_have_the_same_keys_and_placeholders() {
        let en: Value = serde_json::from_str(BUILT_IN[0].1).unwrap();
        for (code, text) in BUILT_IN {
            assert_eq!(
                keys(text),
                keys(BUILT_IN[0].1),
                "{code}.json keys differ from en.json"
            );
            let v: Value = serde_json::from_str(text).unwrap();
            for (k, s) in v.as_object().unwrap() {
                assert_eq!(
                    placeholders(s.as_str().unwrap()),
                    placeholders(en[k].as_str().unwrap()),
                    "{code}.json: placeholders of {k}"
                );
            }
        }
    }

    /// Every key the code asks for exists in English.
    #[test]
    fn every_key_used_in_the_code_exists() {
        let en = keys(BUILT_IN[0].1);
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut files = vec![root.join("ui/app.slint")];
        for dir in ["src", "src/ui"] {
            for e in std::fs::read_dir(root.join(dir)).unwrap().flatten() {
                if e.path().extension().is_some_and(|x| x == "rs") {
                    files.push(e.path());
                }
            }
        }
        let mut missing = vec![];
        for f in files {
            let text = std::fs::read_to_string(&f).unwrap();
            for marker in [
                "tr!(\"",
                "L.t(\"",
                "L.f(\"",
                "L.f2(\"",
                "i18n::t(\"",
                "i18n::tf(\"",
            ] {
                for part in text.split(marker).skip(1) {
                    let key = part.split('"').next().unwrap();
                    if key != "key" && !key.starts_with("../") && !en.contains(key) {
                        missing.push(format!("{}: {key}", f.display()));
                    }
                }
            }
        }
        assert!(missing.is_empty(), "missing keys: {missing:#?}");
    }

    #[test]
    fn switching_and_fallback() {
        // A private copy, so tests running at the same time keep their language.
        let mut st = built_in();
        assert_eq!(choose(&mut st, "pl"), "pl");
        assert_eq!(lookup(&st, "nav.overview"), "Przegląd");
        assert_eq!(choose(&mut st, "xx"), "en");
        assert_eq!(lookup(&st, "nav.overview"), "Overview");
        assert_eq!(lookup(&st, "no.such.key"), "no.such.key");
        assert_eq!(
            fill(lookup(&st, "status.updated"), &[("time", "10:42".into())]),
            "Updated at 10:42"
        );
        st.languages[1].strings.remove("nav.overview");
        choose(&mut st, "pl");
        assert_eq!(lookup(&st, "nav.overview"), "Overview");
    }
}
