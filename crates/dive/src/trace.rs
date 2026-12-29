//! Per-run diagnostics. Images live beside, never inside, the conversation log.
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

pub struct Trace {
    dir: PathBuf,
    log: fs::File,
    index: usize,
}

impl Trace {
    pub fn create(session: &Path) -> io::Result<Self> {
        let dir = session.join("dive");
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.recursive(true).create(&dir)?;
        let log = fs::File::create_new(dir.join("trace.jsonl"))?;
        Ok(Self { dir, log, index: 0 })
    }

    pub fn event(&mut self, mut event: Value) -> io::Result<()> {
        event["time_ms"] = json!(pie_core::config::now().as_millis());
        event["step"] = json!(self.index);
        let mut line = serde_json::to_vec(&event)?;
        line.push(b'\n');
        self.log.write_all(&line)
    }

    fn png(&self, name: String, data: &str) -> io::Result<Value> {
        let bytes = STANDARD.decode(data).map_err(io::Error::other)?;
        let path = self.dir.join(&name);
        fs::File::create_new(&path)?.write_all(&bytes)?;
        Ok(Value::String(name))
    }

    pub fn observation(
        &mut self,
        frame: &Result<Value, String>,
        mut event: Value,
    ) -> io::Result<()> {
        match frame {
            Ok(frame) => {
                let mut observation = frame.clone();
                if let Some(url) = observation.as_object_mut().and_then(|f| f.remove("image")) {
                    let data = url
                        .as_str()
                        .and_then(|s| s.strip_prefix("data:image/png;base64,"))
                        .ok_or_else(|| io::Error::other("无效的观察截图"))?;
                    observation["image"] = self.png(format!("{:04}.png", self.index), data)?;
                }
                event["observation"] = observation;
            }
            Err(e) => event["error"] = json!(e),
        }
        self.event(event)?;
        self.index += 1;
        Ok(())
    }
}
