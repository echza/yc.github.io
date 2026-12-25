//! Messages. English is built in; if the user has the original `WinFlash.ini`
//! its translations are used (that file is ASUS's and is not shipped here).

use std::collections::HashMap;
use std::path::Path;

macro_rules! messages {
    ($($name:ident $key:literal $text:literal;)*) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum Msg { $($name),* }
        impl Msg {
            pub fn key(self) -> &'static str { match self { $(Msg::$name => $key),* } }
            fn english(self) -> &'static str { match self { $(Msg::$name => $text),* } }
        }
    };
}

messages! {
    Unsupported "IDS_UNSUPPORTED" "This BIOS file is not supported. Try a different version.";
    Reminder "IDS_REMINDER" "Updating the BIOS is risky. Do it only when you need to, and read the release notes on the download page first.";
    Browse "IDS_BROWSE" "Choose a BIOS file";
    Reconfirm "IDS_RECONFIRM" "The BIOS will be replaced and the computer restarted. A failed update can leave it unable to start. Continue?";
    DefaultError "IDS_DEFAULT_ERROR" "The BIOS cannot be updated. ";
    UnfoundedFile "IDS_UNFOUNDED_FILE" "BIOS file not found: ";
    UnknownRomType "IDS_UNKNOWN_ROMTYPE" "The installed BIOS does not recognise its ROM type. ";
    UnknownSign "IDS_UNKNOWN_SIGN" "The file holds no usable BIOS for this computer.";
    RomInfo "IDS_ROM_INFO" "Installed BIOS";
    RomType "IDS_ROM_TYPE" "ROM type:";
    Model "IDS_MODEL" "Model:";
    Version "IDS_VERSION" "Version:";
    Date "IDS_DATE" "Date:";
    ImageInfo "IDS_IMAGE_INFO" "BIOS file";
    FileName "IDS_FILENAME" "File name:";
    Message "IDS_MESSAGE" "Message";
    Erase "IDS_ERASE" "Erase";
    Flash "IDS_FLASH" "Write";
    Verify "IDS_VERIFY" "Verify";
    Exit "IDS_EXIT" "Click Exit to close.";
    Retry "IDS_RETRY" "Click Flash to try again. Do not turn the computer off.";
    FormatConfirmed "IDS_FORMAT_CONFIMED" "The file is suitable. Click Flash to update the BIOS.";
    BackupFailed "IDS_BACKUP_FAILED" "The installed BIOS could not be backed up. ";
    InvalidSize "IDS_INVALID_SIZE" "The BIOS file has an invalid size. ";
    UnknownFileVer "IDS_UNKNOWN_FILE_VER" "No version information in the BIOS file. ";
    UnknownBiosVer "IDS_UNKNOWN_BIOS_VER" "No version information in the installed BIOS. ";
    ModelMismatched "IDS_MODEL_MISMATCHED" "The BIOS file is for a different model. ";
    Downgrade "IDS_DOWNGRADE" "The BIOS file is not newer than the installed BIOS. ";
    Updating "IDS_ERASING" "Updating. This takes a few minutes. Do not turn the computer off.";
    EraseFailed "IDS_ERASE_FAILED" "The ROM could not be erased. ";
    FlashFailed "IDS_FLASH_FAILED" "The ROM could not be written. ";
    VerifyFailed "IDS_VERIFY_FAILED" "The ROM does not match the BIOS file. ";
    Reboot "IDS_REBOOT" "The BIOS was updated. Click Exit to restart.";
    Shutdown "IDS_SHUTDOWN" "The BIOS was updated. Click Exit to shut down.";
    AtpNoTime "IDS_ATP_NOTIME" "Intel Anti-Theft: too little time remains on its timer.";
    PowerPrerequisite "IDS_POWER_PREREQUISITE" "Connect the power adapter and charge the battery to at least 20%.";
    InvalidBios "IDS_INVALID_BIOS" "Invalid BIOS file. ";
}

#[derive(Default)]
pub struct Strings(HashMap<String, String>);

impl Strings {
    pub fn get(&self, m: Msg) -> &str {
        self.0.get(m.key()).map_or(m.english(), String::as_str)
    }

    pub fn load(path: &Path, locale: &str) -> std::io::Result<Self> {
        Ok(Self::parse(&decode(&std::fs::read(path)?), locale))
    }

    fn parse(text: &str, locale: &str) -> Self {
        let mut sections: HashMap<&str, HashMap<String, String>> = HashMap::new();
        let mut cur = "";
        for line in text.lines().map(str::trim) {
            if let Some(s) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
                cur = s;
            } else if let Some((k, v)) = line.split_once('=').filter(|_| !line.starts_with(';')) {
                let v = v.trim();
                let v = v.strip_prefix('"').and_then(|v| v.strip_suffix('"')).unwrap_or(v);
                sections.entry(cur).or_default().insert(k.trim().into(), v.into());
            }
        }
        let want = lang_id(locale);
        let name = sections.get("Language").and_then(|l| {
            l.iter().find_map(|(k, v)| {
                (u32::from_str_radix(k.trim_start_matches("0x"), 16).ok()? == want).then(|| v.clone())
            })
        });
        Self(name.and_then(|n| sections.remove(n.as_str())).unwrap_or_default())
    }
}

fn decode(b: &[u8]) -> String {
    match b {
        [0xff, 0xfe, rest @ ..] => {
            let w: Vec<u16> = rest.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
            String::from_utf16_lossy(&w)
        }
        _ => String::from_utf8_lossy(b).into_owned(),
    }
}

/// Windows language identifiers used by the `[Language]` section.
fn lang_id(locale: &str) -> u32 {
    let l = locale.split(['.', '@']).next().unwrap_or("");
    match (l, l.split('_').next().unwrap_or("")) {
        ("zh_CN" | "zh_SG", _) => 0x804,
        ("pt_BR", _) => 0x416,
        (_, lang) => match lang {
            "ar" => 0x401, "zh" => 0x404, "cs" => 0x405, "de" => 0x407, "es" => 0x40a,
            "fr" => 0x40c, "it" => 0x410, "ja" => 0x411, "ko" => 0x412, "nl" => 0x413,
            "pt" => 0x816, "ru" => 0x419, _ => 0x409,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ini() {
        let t = "[Language]\r\n0x407=GER\r\n;0x415=PL\r\n[GER]\r\nIDS_MODEL =   \"Modell:\"\r\n";
        assert_eq!(Strings::parse(t, "de_DE.UTF-8").get(Msg::Model), "Modell:");
        assert_eq!(Strings::parse(t, "de_DE.UTF-8").get(Msg::Date), "Date:");
        assert_eq!(Strings::parse(t, "pl_PL").get(Msg::Model), "Model:");
        let mut b = vec![0xff, 0xfe];
        b.extend("ä".encode_utf16().flat_map(u16::to_le_bytes));
        assert_eq!(decode(&b), "ä");
    }
}
