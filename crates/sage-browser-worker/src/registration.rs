//! Explicit user setup, never an adapter/model-callable operation.
use crate::HostResult;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::{fs, io::Write, path::Path};

pub fn command(arguments: &[String]) -> HostResult<()> {
    let [
        operation,
        profile_flag,
        profile,
        extension_flag,
        extension,
        browser_flag,
        browser,
    ] = arguments
    else {
        return Err(
            "Expected --register --data-dir PROFILE --extension-id ID --browser chrome|edge|brave"
                .into(),
        );
    };
    if operation != "--register"
        || profile_flag != "--data-dir"
        || extension_flag != "--extension-id"
        || browser_flag != "--browser"
    {
        return Err("Invalid browser registration arguments".into());
    }
    let home =
        std::env::var_os("HOME").ok_or("The current account home directory is unavailable")?;
    let home = Path::new(&home);
    if !home.is_absolute() {
        return Err("The current account home directory is invalid".into());
    }
    let browser_path = match browser.as_str() {
        "chrome" => "Google/Chrome",
        "edge" => "Microsoft Edge",
        "brave" => "BraveSoftware/Brave-Browser",
        _ => return Err("Choose Chrome, Edge or Brave explicitly".into()),
    };
    let registry = home
        .join("Library/Application Support")
        .join(browser_path)
        .join("NativeMessagingHosts");
    install(
        extension,
        &std::env::current_exe()?.canonicalize()?,
        Path::new(profile),
        &registry,
    )?;
    println!(
        "Registered with this Sage profile. Keep Sage open and reload the companion in Chrome to connect now. Opening a new tab does not need page pairing; click the toolbar button only to pair a page for its controls."
    );
    Ok(())
}

fn private_directory(path: &Path) -> HostResult<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir()
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.mode() & 0o077 != 0
    {
        return Err(
            "Sage browser setup requires a private profile directory owned by this account".into(),
        );
    }
    Ok(())
}

fn quote(path: &Path) -> HostResult<String> {
    let value = path
        .to_str()
        .filter(|value| !value.chars().any(char::is_control))
        .ok_or("Browser setup paths must be UTF-8 without control characters")?;
    Ok(format!("'{}'", value.replace('\'', "'\\''")))
}

fn write_atomic(path: &Path, bytes: &[u8], mode: u32) -> HostResult<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata)
            if !metadata.is_file()
                || metadata.uid() != rustix::process::geteuid().as_raw()
                || metadata.nlink() != 1 =>
        {
            return Err("Refusing to replace an unsafe existing browser registration file".into());
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let mut nonce = [0_u8; 16];
    getrandom::fill(&mut nonce).map_err(|_| "Randomness unavailable")?;
    let suffix = nonce
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let staged = path
        .parent()
        .ok_or("Missing registration parent")?
        .join(format!(".sage-registration-{suffix}"));
    let result = (|| -> HostResult<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&staged)?;
        file.set_permissions(fs::Permissions::from_mode(mode))?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&staged, path)?;
        Ok(())
    })();
    if staged.exists() {
        let _ = fs::remove_file(&staged);
    }
    result
}

pub(crate) fn install(
    extension: &str,
    executable: &Path,
    profile: &Path,
    registry: &Path,
) -> HostResult<serde_json::Value> {
    if extension.len() != 32 || !extension.bytes().all(|byte| (b'a'..=b'p').contains(&byte)) {
        return Err("Enter the exact 32-letter ID shown for Sage Browser Companion in the browser's Extensions page".into());
    }
    sage_core::config::CoreConfig::existing_profile(profile)?;
    private_directory(profile)?;
    let executable_metadata = fs::metadata(executable)?;
    if !executable.is_absolute()
        || !executable_metadata.is_file()
        || executable_metadata.mode() & 0o111 == 0
    {
        return Err("The packaged Sage browser worker is unavailable".into());
    }
    let shim = format!(
        "#!/bin/sh\nexec {} --data-dir {} \"$@\"\n",
        quote(executable)?,
        quote(profile)?
    );
    let directory = profile.join("browser-host");
    if !directory.exists() {
        fs::create_dir(&directory)?;
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
    }
    private_directory(&directory)?;
    if let Ok(metadata) = fs::symlink_metadata(registry) {
        if !metadata.is_dir() || metadata.uid() != rustix::process::geteuid().as_raw() {
            return Err("The browser native messaging directory is unsafe".into());
        }
    }
    let wrapper = directory.join("sage-browser-host");
    let manifest = serde_json::json!({"name":"com.ivanpadeliya.sage.browser", "description":"Sage local browser adapter",
        "path":wrapper, "type":"stdio", "allowed_origins":[format!("chrome-extension://{extension}/")]});
    let bytes = serde_json::to_vec_pretty(&manifest)?;
    write_atomic(&wrapper, shim.as_bytes(), 0o700)?;
    write_atomic(&profile.join("browser-host.json"), &bytes, 0o600)?;
    fs::create_dir_all(registry)?;
    write_atomic(
        &registry.join("com.ivanpadeliya.sage.browser.json"),
        &bytes,
        0o600,
    )?;
    Ok(manifest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registration_quotes_exact_paths_and_routes_to_only_the_selected_profile() {
        let temporary = tempfile::Builder::new()
            .prefix("sage-br-")
            .tempdir_in("/tmp")
            .unwrap();
        let root = temporary.path().canonicalize().unwrap();
        let profile = root.join("a 'b' $(touch NO)");
        fs::create_dir(&profile).unwrap();
        fs::set_permissions(&profile, fs::Permissions::from_mode(0o700)).unwrap();
        let executable = root.join("worker 'binary'");
        fs::write(&executable, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let registry = root.join("Chrome/NativeMessagingHosts");
        let extension = "a".repeat(32);
        let manifest = install(&extension, &executable, &profile, &registry).unwrap();
        let origin = format!("chrome-extension://{extension}/");
        let output = std::process::Command::new(manifest["path"].as_str().unwrap())
            .arg(&origin)
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!("--data-dir\n{}\n{origin}\n", profile.display())
        );
        assert!(!root.join("NO").exists());
        let registered: serde_json::Value = serde_json::from_slice(
            &fs::read(registry.join("com.ivanpadeliya.sage.browser.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(registered, manifest);
        assert_eq!(
            fs::metadata(profile.join("browser-host/sage-browser-host"))
                .unwrap()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(profile.join("browser-host.json"))
                .unwrap()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[test]
    fn unsafe_extension_profile_and_registration_files_are_refused() {
        let temporary = tempfile::Builder::new()
            .prefix("sage-br-")
            .tempdir_in("/tmp")
            .unwrap();
        let root = temporary.path().canonicalize().unwrap();
        let worker = std::env::current_exe().unwrap();
        let registry = root.join("registry");
        assert!(install("invalid", &worker, &root, &registry).is_err());
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(install(&"a".repeat(32), &worker, &root, &registry).is_err());
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let other = root.join("keep");
        fs::write(&other, "preserve").unwrap();
        std::os::unix::fs::symlink(&other, root.join("browser-host.json")).unwrap();
        assert!(install(&"a".repeat(32), &worker, &root, &registry).is_err());
        assert_eq!(fs::read_to_string(other).unwrap(), "preserve");
        assert!(!registry.exists());
    }
}
