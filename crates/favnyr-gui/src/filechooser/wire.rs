//! Bounded frames for the private coordinator/dialog socket.

use super::protocol::{ChooserOptions, Options, Reply};
use anyhow::{Result, ensure};
use std::io::{Read, Write};
use zbus::zvariant::{
    LE,
    serialized::{Context, Data},
};

const MAX_FRAME: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy)]
pub(super) enum Method {
    Open,
    Save,
    Many,
}

impl Method {
    pub(super) fn parse(
        self,
        title: String,
        parent: &str,
        options: Options,
    ) -> zbus::fdo::Result<ChooserOptions> {
        match self {
            Self::Open => ChooserOptions::parse(title, parent, options),
            Self::Save => ChooserOptions::parse_save(title, parent, options),
            Self::Many => ChooserOptions::parse_many(title, parent, options),
        }
    }
}

fn context() -> Context {
    Context::new_dbus(LE, 0)
}

fn check_size(size: zbus::zvariant::serialized::Size) -> Result<()> {
    ensure!(
        size.num_fds() == 0,
        "File descriptors are not supported in dialog frames"
    );
    ensure!(size.size() <= MAX_FRAME, "Dialog frame is too large");
    Ok(())
}

fn bytes(data: Data<'_, '_>) -> Result<Vec<u8>> {
    ensure!(
        data.fds().is_empty(),
        "File descriptors are not supported in dialog frames"
    );
    ensure!(data.len() <= MAX_FRAME, "Dialog frame is too large");
    Ok(data.bytes().to_vec())
}

pub(super) fn encode_request(
    method: Method,
    title: &str,
    parent: &str,
    options: &Options,
) -> Result<Vec<u8>> {
    let method = match method {
        Method::Open => 0u8,
        Method::Save => 1,
        Method::Many => 2,
    };
    let request = (method, title, parent, options);
    check_size(zbus::zvariant::serialized_size(context(), &request)?)?;
    bytes(zbus::zvariant::to_bytes(context(), &request)?)
}

pub(super) fn decode_request(bytes: &[u8]) -> Result<ChooserOptions> {
    let data = Data::new(bytes, context());
    let ((method, title, parent, options), used): ((u8, String, String, Options), _) =
        data.deserialize()?;
    ensure!(used == bytes.len(), "Trailing dialog request data");
    let method = match method {
        0 => Method::Open,
        1 => Method::Save,
        2 => Method::Many,
        _ => anyhow::bail!("Unknown dialog method"),
    };
    Ok(method.parse(title, &parent, options)?)
}

pub(super) fn encode_reply(reply: &Reply) -> Result<Vec<u8>> {
    check_size(zbus::zvariant::serialized_size(context(), reply)?)?;
    bytes(zbus::zvariant::to_bytes(context(), reply)?)
}

pub(super) fn decode_reply(bytes: &[u8]) -> Result<Reply> {
    let data = Data::new(bytes, context());
    let (reply, used): (Reply, _) = data.deserialize()?;
    ensure!(used == bytes.len() && reply.0 <= 2, "Invalid dialog reply");
    ensure!(
        reply.0 == 0 || reply.1.is_empty(),
        "Failed dialog returned selection data"
    );
    Ok(reply)
}

pub(super) fn write_frame(mut output: impl Write, bytes: &[u8]) -> Result<()> {
    ensure!(
        !bytes.is_empty() && bytes.len() <= MAX_FRAME,
        "Invalid dialog frame length"
    );
    output.write_all(&(bytes.len() as u32).to_le_bytes())?;
    output.write_all(bytes)?;
    output.flush()?;
    Ok(())
}

pub(super) fn read_frame(mut input: impl Read) -> Result<Vec<u8>> {
    let mut size = [0; 4];
    input.read_exact(&mut size)?;
    let size = u32::from_le_bytes(size) as usize;
    ensure!(size > 0 && size <= MAX_FRAME, "Invalid dialog frame length");
    let mut bytes = vec![0; size];
    input.read_exact(&mut bytes)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt;
    #[test]
    fn frames_preserve_native_paths_and_reject_truncation_and_extra_data() {
        let options = Options::from([(
            "current_folder".into(),
            zbus::zvariant::Value::from(b"/folder01/\xff\0".to_vec())
                .try_to_owned()
                .unwrap(),
        )]);
        let encoded = encode_request(Method::Open, "Choose", "x11:12", &options).unwrap();
        let mut frame = Vec::new();
        write_frame(&mut frame, &encoded).unwrap();
        let parsed = decode_request(&read_frame(frame.as_slice()).unwrap()).unwrap();
        assert_eq!(
            parsed.folder.unwrap().as_os_str().as_bytes(),
            b"/folder01/\xff"
        );
        assert_eq!(parsed.parent, super::super::parent::Parent::X11(0x12));
        assert!(read_frame(&frame[..frame.len() - 1]).is_err());
        assert!(read_frame(u32::MAX.to_le_bytes().as_slice()).is_err());
        assert!(read_frame([0u8; 4].as_slice()).is_err());
        let mut extra = encoded.clone();
        extra.push(0);
        assert!(decode_request(&extra).is_err());
        let mut unknown = encoded;
        unknown[0] = 9;
        assert!(decode_request(&unknown).is_err());
        for status in 0..=2 {
            let reply = (status, Options::new());
            assert_eq!(
                decode_reply(&encode_reply(&reply).unwrap()).unwrap().0,
                status
            );
        }
        assert!(decode_reply(&encode_reply(&(3, Options::new())).unwrap()).is_err());
        for method in [Method::Open, Method::Save, Method::Many] {
            let options = Options::from([(
                "files".into(),
                zbus::zvariant::Value::from(vec![b"file01\xff.txt\0".to_vec()])
                    .try_to_owned()
                    .unwrap(),
            )]);
            let parsed =
                decode_request(&encode_request(method, "", "", &options).unwrap()).unwrap();
            assert_eq!(parsed.save_name.is_some(), matches!(method, Method::Save));
            assert_eq!(parsed.save_names.is_some(), matches!(method, Method::Many));
        }
    }
}
