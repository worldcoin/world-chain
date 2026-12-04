use std::{env, error::Error, path::Path};

mod build_profile;

use vergen::{Build, Cargo, Emitter};
use vergen_git2::Git2;

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo:rerun-if-env-changed=VERGEN_GIT_SHA");
    println!("cargo:rerun-if-env-changed=WORLD_CHAIN_RELEASE_VERSION");

    let supplied_sha = env::var("VERGEN_GIT_SHA")
        .ok()
        .filter(|sha| !sha.trim().is_empty());
    let mut emitter = Emitter::default();

    emitter.add_instructions(&Build::builder().build_timestamp(true).build())?;
    emitter.add_instructions(&Cargo::builder().features(true).target_triple(true).build())?;
    if supplied_sha.is_none() {
        emitter.add_instructions(
            &Git2::builder()
                .describe(false, true, None)
                .dirty(true)
                .sha(false)
                .build(),
        )?;
    }

    emitter.emit_and_set()?;

    let sha = env::var("VERGEN_GIT_SHA")?;
    let short_sha = sha
        .get(..7)
        .ok_or("VERGEN_GIT_SHA must be at least 7 characters")?;
    let pkg_version = env!("CARGO_PKG_VERSION");
    let release_tag = match env::var("WORLD_CHAIN_RELEASE_VERSION") {
        Ok(tag) => tag,
        Err(env::VarError::NotPresent) => String::new(),
        Err(error) => return Err(error.into()),
    };
    let build_version = if release_tag.is_empty() {
        pkg_version
    } else {
        let version = release_tag
            .strip_prefix('v')
            .ok_or("WORLD_CHAIN_RELEASE_VERSION must start with v")?;
        let suffix = version.strip_prefix(pkg_version);
        let matches_package = version == pkg_version
            || suffix
                .and_then(|suffix| suffix.strip_prefix('-'))
                .is_some_and(|suffix| {
                    suffix.split(['.', '-']).all(|part| {
                        !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_alphanumeric())
                    })
                });
        if !matches_package {
            return Err("WORLD_CHAIN_RELEASE_VERSION must match the Cargo version with an optional prerelease suffix".into());
        }
        version
    };
    let target = env::var("VERGEN_CARGO_TARGET_TRIPLE")?;
    let out_dir = env::var("OUT_DIR")?;
    let profile = build_profile::from_out_dir(Path::new(&out_dir))?;
    let client_version = format!("world-chain/v{build_version}-{short_sha}/{target}");

    println!("cargo:rustc-env=VERGEN_GIT_SHA={sha}");
    println!("cargo:rustc-env=VERGEN_GIT_SHA_SHORT={short_sha}");
    println!("cargo:rustc-env=WORLD_CHAIN_CLIENT_VERSION={client_version}");
    println!("cargo:rustc-env=RETH_BUILD_PROFILE={profile}");
    println!("cargo:rustc-env=RETH_SHORT_VERSION={build_version} ({short_sha})");
    println!("cargo:rustc-env=RETH_LONG_VERSION_0=Version: {build_version}");
    println!("cargo:rustc-env=RETH_LONG_VERSION_1=Commit SHA: {sha}");
    println!(
        "cargo:rustc-env=RETH_LONG_VERSION_2=Build Timestamp: {}",
        env::var("VERGEN_BUILD_TIMESTAMP")?
    );
    println!(
        "cargo:rustc-env=RETH_LONG_VERSION_3=Build Features: {}",
        env::var("VERGEN_CARGO_FEATURES")?
    );
    println!("cargo:rustc-env=RETH_LONG_VERSION_4=Build Profile: {profile}");
    println!("cargo:rustc-env=RETH_P2P_CLIENT_VERSION={client_version}");

    Ok(())
}
