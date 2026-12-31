// SPDX-License-Identifier: MPL-2.0
//! Opt-in static viewer application output (ADR-11224). No product format changes.

use crate::PackError;
use crate::cook::read_capped;
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Largest player file [`write()`] reads: 256 MiB, room for a player built with debug information.
const MAX_PLAYER_BYTES: u64 = 256 << 20;

/// A hidden name beside `live` for a staged or displaced file, unique within this process.
fn sibling(live: &Path, tag: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let name = live
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    live.with_file_name(format!(
        ".{name}.pwa-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

/// Writes `bytes` to a new temporary file beside `live` and flushes it to disk.
fn stage(live: &Path, bytes: &[u8]) -> std::io::Result<PathBuf> {
    use std::io::Write;
    if let Some(parent) = live.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temp = sibling(live, "new");
    let written = std::fs::File::create(&temp).and_then(|mut file| {
        file.write_all(bytes)?;
        file.sync_all()
    });
    if let Err(error) = written {
        let _ = std::fs::remove_file(&temp);
        return Err(error);
    }
    Ok(temp)
}

/// One file of a publish: its staged bytes, its live path and, once swapped, the previous file.
struct Staged {
    temp: PathBuf,
    live: PathBuf,
    previous: Option<PathBuf>,
    swapped: bool,
}

impl Staged {
    /// Moves the previous file aside, then the staged file into place.
    fn swap(&mut self) -> std::io::Result<()> {
        if self.live.is_file() {
            let previous = sibling(&self.live, "old");
            std::fs::rename(&self.live, &previous)?;
            self.previous = Some(previous);
        }
        std::fs::rename(&self.temp, &self.live)?;
        self.swapped = true;
        Ok(())
    }

    /// Puts the previous file back (or removes a file that did not exist before) and drops the temp.
    fn undo(&self) {
        if self.swapped && self.previous.is_none() {
            let _ = std::fs::remove_file(&self.live);
        }
        if let Some(previous) = &self.previous {
            let _ = std::fs::rename(previous, &self.live);
        }
        let _ = std::fs::remove_file(&self.temp);
    }
}

/// Replaces `files` under `out` as one set, in order: every file is written to a temporary name
/// first, and the renames into place start only after all writes succeed. A failure removes the
/// temporaries and restores any file already replaced, so the previous deployment stays whole.
fn publish(out: &Path, files: &[(&str, &[u8])]) -> Result<(), PackError> {
    let mut staged = Vec::with_capacity(files.len());
    for (file, bytes) in files {
        let live = out.join(file);
        match stage(&live, bytes) {
            Ok(temp) => staged.push(Staged {
                temp,
                live,
                previous: None,
                swapped: false,
            }),
            Err(error) => {
                for file in &staged {
                    file.undo();
                }
                return Err(PackError::new("pack_io", format!("{file}: {error}")));
            }
        }
    }
    let failed = staged.iter_mut().find_map(|file| {
        file.swap()
            .err()
            .map(|error| (file.live.display().to_string(), error))
    });
    if let Some((name, error)) = failed {
        for file in staged.iter().rev() {
            file.undo();
        }
        return Err(PackError::new("pack_io", format!("{name}: {error}")));
    }
    for file in &staged {
        if let Some(previous) = &file.previous {
            let _ = std::fs::remove_file(previous);
        }
    }
    Ok(())
}

/// Write an installable application into an already cooked product `out` folder.
///
/// `player` must contain the matching wasm-bindgen web-target `regia_web.js` and
/// `regia_web_bg.wasm`. `studio`, when present, supplies `env.renv`. The caller serves
/// this folder at a stable HTTPS path. A player file over 256 MiB or an `env.renv` over
/// [`crate::MAX_FILE_BYTES`] is `pack_too_large`. No file in the frozen product package changes.
/// Every file is written to a temporary name before any is renamed into place, the worker last, so
/// a failed write or rename leaves the previous files untouched. Deploy the completed directory
/// atomically at the host.
pub fn write(out: &Path, player: &Path, studio: Option<&Path>) -> Result<(), PackError> {
    let package = crate::read_dir(out)?;
    let mut assets = BTreeMap::<String, Vec<u8>>::new();
    assets.insert(
        crate::MANIFEST_FILE.into(),
        read_capped(&out.join(crate::MANIFEST_FILE), crate::MAX_MANIFEST_BYTES)?,
    );
    for file in &package.manifest.files {
        assets.insert(
            file.path.clone(),
            read_capped(&out.join(&file.path), crate::MAX_FILE_BYTES)?,
        );
    }
    for file in ["regia_web.js", "regia_web_bg.wasm"] {
        assets.insert(file.into(), read_capped(&player.join(file), MAX_PLAYER_BYTES)?);
    }
    if let Some(studio) = studio {
        assets.insert(
            "studio/env.renv".into(),
            read_capped(&studio.join("env.renv"), crate::MAX_FILE_BYTES)?,
        );
    }
    // Small generated PNG platform resources use the cook's existing image encoder.
    assets.insert("icon-192.png".into(), icon(192)?);
    assets.insert("icon-512.png".into(), icon(512)?);
    let manifest = json!({
        "id":"./", "name":"Regia Viewer", "short_name":"Viewer", "lang":"en-US",
        "start_url":"./index.html", "scope":"./", "display":"standalone",
        "background_color":"#17202a", "theme_color":"#17202a",
        "icons":[{"src":"icon-192.png","sizes":"192x192","type":"image/png"},
                 {"src":"icon-512.png","sizes":"512x512","type":"image/png"}]
    });
    assets.insert(
        "manifest.webmanifest".into(),
        serde_json::to_vec_pretty(&manifest).map_err(|e| PackError::new("pack_io", e.to_string()))?,
    );
    let messages: BTreeMap<&str, &str> = crate::STARTUP_MESSAGES
        .lines()
        .filter_map(|line| line.split_once(" = "))
        .collect();
    let fallback = FALLBACK
        .replace(
            "{{message}}",
            messages
                .get("viewer-startup-fetch-failed")
                .copied()
                .unwrap_or("viewer-startup-fetch-failed"),
        )
        .replace(
            "{{retry}}",
            messages
                .get("viewer-startup-retry")
                .copied()
                .unwrap_or("viewer-startup-retry"),
        );
    let messages = serde_json::to_string(&messages).map_err(|e| PackError::new("pack_io", e.to_string()))?;
    let options = if studio.is_some() {
        r#"{studio:"./studio/"}"#
    } else {
        "{}"
    };
    // The overlay categories, plus a first frame that fails while the shell is still starting.
    let categories: BTreeMap<&str, &str> = crate::STARTUP_CATEGORIES
        .iter()
        .copied()
        .chain([("render_failed", "render-failed")])
        .collect();
    let categories =
        serde_json::to_string(&categories).map_err(|e| PackError::new("pack_io", e.to_string()))?;
    assets.insert(
        "index.html".into(),
        SHELL
            .replace("/*OPTIONS*/{}", options)
            .replace("/*MESSAGES*/{}", &messages)
            .replace("/*CATEGORIES*/{}", &categories)
            .into_bytes(),
    );
    assets.insert("startup-error.html".into(), fallback.into_bytes());
    let hashes: BTreeMap<&str, String> = assets
        .iter()
        .map(|(path, bytes)| (path.as_str(), blake3::hash(bytes).to_hex().to_string()))
        .collect();
    let table = serde_json::to_string(&hashes).map_err(|e| PackError::new("pack_io", e.to_string()))?;
    let mut generation = blake3::Hasher::new();
    generation.update(table.as_bytes());
    generation.update(WORKER.as_bytes());
    let version = generation.finalize().to_hex().to_string();
    let worker = WORKER
        .replace("/*ASSETS*/{}", &table)
        .replace("/*VERSION*/\"\"", &format!("\"{version}\""));
    // The worker goes last: a browser that sees the new sw.js finds every file it lists.
    let mut files: Vec<(&str, &[u8])> = assets
        .iter()
        .map(|(path, bytes)| (path.as_str(), bytes.as_slice()))
        .collect();
    files.push(("sw.js", worker.as_bytes()));
    publish(out, &files)
}

fn icon(side: u32) -> Result<Vec<u8>, PackError> {
    use image::ImageEncoder;
    let mut bytes = Vec::new();
    let pixels = [23u8, 32, 42, 255].repeat((side * side) as usize);
    image::codecs::png::PngEncoder::new(&mut bytes)
        .write_image(&pixels, side, side, image::ExtendedColorType::Rgba8)
        .map_err(|e| PackError::new("pack_io", e.to_string()))?;
    Ok(bytes)
}

const FALLBACK: &str = r##"<!doctype html><html lang="en-US"><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>Viewer startup</title><style>body{background:#17202a;color:#fff;font:16px/1.5 system-ui;padding:24px}button{min-width:44px;min-height:44px;font:inherit}</style><main role="alert"><p>{{message}}</p><form action="./index.html" method="get"><button type="submit">{{retry}}</button></form></main></html>"##;

const SHELL: &str = r##"<!doctype html><html lang="en-US"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><meta name="theme-color" content="#17202a"><link rel="manifest" href="manifest.webmanifest"><link rel="apple-touch-icon" href="icon-192.png"><title>Regia Viewer</title><style>html,body{margin:0;height:100%;background:#17202a}main{position:relative;width:100%;height:100%}canvas{display:block;width:100%;height:100%}#startup{position:absolute;inset:0;padding:24px;color:white;background:#17202a;font:16px/1.5 system-ui}button{min-width:44px;min-height:44px;font:inherit}</style></head><body><main><canvas id="view" aria-label="Product viewer"></canvas><section id="startup" role="alert" hidden><p id="message"></p><button type="button">Retry</button></section></main><script type="module">
const canvas=document.querySelector('canvas'), startup=document.querySelector('#startup');
const messages=/*MESSAGES*/{};
const categories=/*CATEGORIES*/{};
startup.querySelector('button').textContent=messages['viewer-startup-retry'];
startup.querySelector('button').onclick=()=>location.reload();
// A repaired origin can keep the same package hash. Discard a damaged local generation before Retry.
document.addEventListener('click',event=>{
  const button=event.target.closest?.('[data-regia-startup-error] button');
  const category=button?.closest('[data-regia-startup-error]').dataset.regiaStartupError;
  if(!navigator.onLine||!['package_damaged','hash_mismatch'].includes(category))return;
  event.preventDefault();event.stopImmediatePropagation();
  (async()=>{
    const registration=await navigator.serviceWorker?.getRegistration();
    if(registration){const prefix='regia-viewer:'+registration.scope+':';for(const name of await caches.keys())if(name.startsWith(prefix))await caches.delete(name);}
    location.reload();
  })().catch(()=>location.reload());
},true);
try {
  if ('serviceWorker' in navigator) {
    let firstControl=!navigator.serviceWorker.controller;
    navigator.serviceWorker.addEventListener('controllerchange',()=>{if(firstControl){firstControl=false;}else{location.reload();}});
    const registration=await navigator.serviceWorker.register('./sw.js',{updateViaCache:'none'});
    if(registration.active && navigator.onLine)await registration.update().catch(()=>{});
    const worker=registration.installing||registration.waiting||registration.active;
    if(!worker)throw new Error('Viewer offline cache installation failed');
    if(worker && worker.state!=='activated')await new Promise((resolve,reject)=>{
      const changed=()=>{
        if(worker.state==='activated'||(worker.state==='redundant'&&registration.active)){
          worker.removeEventListener('statechange',changed);resolve();
        }else if(worker.state==='redundant'){
          worker.removeEventListener('statechange',changed);reject(new Error('Viewer offline cache installation failed'));
        }
      };
      worker.addEventListener('statechange',changed);changed();
    });
  }
  const module=await import('./regia_web.js');
  await module.default();
  const viewer=await module.RegiaViewer.create(canvas,/*OPTIONS*/{});
  window.regiaViewer=viewer;
  await viewer.open('./');
  window.regiaReady=true;
} catch(error) {
  // API failures already displayed their localized overlay. This fallback covers module download/init,
  // including WebAssembly.Memory.grow RangeError, before a Rust viewer can exist.
  if (!document.querySelector('[data-regia-startup-error]')) {
    // A player rejection carries its own code; the JS error type is only a guess for one without.
    const category=typeof error?.code==='string'&&Object.prototype.hasOwnProperty.call(categories,error.code)?categories[error.code]:null;
    const damaged=error instanceof SyntaxError||(typeof WebAssembly!=='undefined'&&(error instanceof WebAssembly.CompileError||error instanceof WebAssembly.LinkError));
    const code=category?(category==='no-gpu'?'no_webgpu_or_webgl2':category.replaceAll('-','_')):error instanceof RangeError?'out_of_memory':damaged?'package_damaged':navigator.onLine?'fetch_failed':'offline';
    startup.dataset.regiaStartupError=code;
    document.querySelector('#message').textContent=messages['viewer-startup-'+(category||code.replaceAll('_','-'))];
    startup.hidden=false;
    if(!error?.code)canvas.dispatchEvent(new CustomEvent('regia-error',{detail:{type:'error',code,message:error?.message||String(error)}}));
  }
}
</script></body></html>"##;

// Original cache-generation protocol derived from the W3C Service Workers and Manifest specifications.
// Requests are keyed by content hash; installation copies unchanged responses from this scope's old cache.
const WORKER: &str = r##"const ASSETS=/*ASSETS*/{};
const VERSION=/*VERSION*/"";
const ROOT=self.registration.scope;
const PREFIX='regia-viewer:'+ROOT+':';
const CACHE=PREFIX+VERSION;
const key=path=>new URL(path+'?regia_hash='+ASSETS[path],ROOT).href;
self.addEventListener('install',event=>event.waitUntil((async()=>{
  const cache=await caches.open(CACHE);
  const previous=(await caches.keys()).filter(name=>name.startsWith(PREFIX)&&name!==CACHE);
  try {
    for(const path of Object.keys(ASSETS)) {
      const url=key(path);
      if(await cache.match(url))continue;
      let response;
      for(const name of previous){response=await (await caches.open(name)).match(url);if(response)break;}
      if(!response){response=await fetch(new Request(url,{cache:'reload'}));if(!response.ok)throw new Error('PWA download failed');}
      await cache.put(url,response);
    }
  }catch(error){await caches.delete(CACHE);throw error;}
  await self.skipWaiting();
})()));
self.addEventListener('activate',event=>event.waitUntil((async()=>{
  await self.clients.claim();
  for(const name of await caches.keys())if(name.startsWith(PREFIX)&&name!==CACHE)await caches.delete(name);
})()));
self.addEventListener('fetch',event=>{
  if(event.request.method!=='GET')return;
  const url=new URL(event.request.url);
  if(!url.href.startsWith(ROOT))return;
  let path=url.pathname.slice(new URL(ROOT).pathname.length);
  if(path==='')path='index.html';
  if(!Object.prototype.hasOwnProperty.call(ASSETS,path))return;
  event.respondWith((async()=>{
    const cache=await caches.open(CACHE);
    const response=await cache.match(key(path));
    if(response)return response;
    const fresh=await fetch(new Request(key(path),{cache:'reload'}));
    if(fresh.ok){try{await cache.put(key(path),fresh.clone());}catch{}}
    return fresh;
  })());
});
"##;
