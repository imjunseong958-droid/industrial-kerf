//! What an export asks kerfd for and where it goes: the qualities the
//! toolbar's Export renders, and the request for each.

use kerf_bridge::event::{RenderCodec, RenderQuality};
use kerf_bridge::{Command, ExportRequest};
use std::path::Path;

/// Where Finish's deliveries go, inside the project.
pub const DELIVERIES: &str = "deliveries/";

/// The `export` request for `quality` in `project`. A master or a review
/// copy (H.264) goes into the project's deliveries/, named after its
/// folder: `<folder>_master`, `<folder>_draft`. Another quality (a full
/// render, a preview), or a project with no folder name, goes where kerfd
/// puts it, under its own name.
pub fn export_request(project: Option<&Path>, quality: RenderQuality) -> Command {
    let folder = project
        .and_then(Path::file_name)
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.trim().is_empty());
    let delivered = match quality {
        RenderQuality::Master => Some("master"),
        RenderQuality::Review => Some("draft"),
        _ => None,
    };
    let mut request = kerf_bridge::ExportRequest {
        codec: (quality == RenderQuality::Review).then_some(RenderCodec::H264),
        quality,
        ..kerf_bridge::ExportRequest::default()
    };
    if let (Some(folder), Some(suffix)) = (folder, delivered) {
        request.output = Some(DELIVERIES.to_owned());
        request.name = Some(format!("{folder}_{suffix}"));
    }
    Command::Export(request)
}

/// What the toolbar's Export renders in one press, as its menu chooses it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Quality {
    /// The finished file: ProRes 422 HQ.
    #[default]
    Master,
    /// A review copy: H.264.
    Draft,
}

impl Quality {
    pub const ALL: [Quality; 2] = [Quality::Master, Quality::Draft];

    /// As the bridge's `export` takes it.
    pub fn wire(self) -> RenderQuality {
        match self {
            Quality::Master => RenderQuality::Master,
            Quality::Draft => RenderQuality::Review,
        }
    }

    /// As File ▸ Export… asks the registry's `file.export` for it: the
    /// full-size render for Master, a preview for Draft, both where kerfd
    /// puts them rather than into deliveries/.
    pub fn file_wire(self) -> RenderQuality {
        match self {
            Quality::Master => RenderQuality::Full,
            Quality::Draft => RenderQuality::Preview,
        }
    }

    /// As people read it, after "Export" on the button.
    pub fn name(self) -> &'static str {
        match self {
            Quality::Master => "Master",
            Quality::Draft => "Draft",
        }
    }

    /// What it makes, as its row in the menu says.
    pub fn makes(self) -> &'static str {
        match self {
            Quality::Master => "ProRes 422 HQ",
            Quality::Draft => "H.264 review",
        }
    }

    /// What the button does with it, as its tooltip says.
    pub fn action(self) -> &'static str {
        match self {
            Quality::Master => "Export master",
            Quality::Draft => "Export draft",
        }
    }
}

/// What an `export` command asks for; None for any other command.
pub fn export_of(command: &Command) -> Option<&ExportRequest> {
    match command {
        Command::Export(request) => Some(request),
        _ => None,
    }
}

/// The folder a render goes into as people read it: ending in a slash
/// ("deliveries/", "/Volumes/out/").
pub fn shown_folder(folder: &str) -> String {
    if folder.ends_with('/') || folder.ends_with('\\') {
        folder.to_owned()
    } else {
        format!("{folder}/")
    }
}
