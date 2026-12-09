//! What of a glTF file's JSON more than one of Kerf's readers reads, as glTF names it: its
//! scenes, nodes, meshes and their primitives' attributes and morph targets, skins, and the
//! accessors, buffer views and buffers the numbers are in. What only one reader reads
//! (materials, pictures, cameras, animations, extras of its own) it reads beside this, with
//! the same rules ([`as_said`] and on).
//!
//! Each field reads on its own, as when the JSON was read by key. A field the file leaves out,
//! says as `null`, or says as a value of another kind (`"mesh": "0"`) reads as one left out; an
//! object said as anything but an object says nothing of what it would hold; and in a list,
//! each item reads on its own. So what a file says wrong fails it where it is used, and not
//! where it is read: a part no node shows fails nothing.

use std::collections::BTreeMap;

use serde::de::{DeserializeOwned, Deserializer, IgnoredAny};
use serde::Deserialize;
use serde_json::Value as Json;

use super::{Component, Elements, Error, Shape};

/// The parts of a file's JSON its readers share.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Document {
    /// The scene it opens on.
    #[serde(deserialize_with = "as_said")]
    pub scene: Option<usize>,
    #[serde(deserialize_with = "each_said")]
    pub scenes: Vec<Scene>,
    #[serde(deserialize_with = "each_said")]
    pub nodes: Vec<Node>,
    #[serde(deserialize_with = "each_said")]
    pub meshes: Vec<Mesh>,
    #[serde(deserialize_with = "each_said")]
    pub accessors: Vec<Accessor>,
    #[serde(deserialize_with = "each_said")]
    pub buffer_views: Vec<BufferView>,
    #[serde(deserialize_with = "each_said")]
    pub buffers: Vec<Buffer>,
    #[serde(deserialize_with = "each_said")]
    pub skins: Vec<Skin>,
}

impl Document {
    /// A file's JSON as these types: JSON that is no object holds none of them.
    pub fn of(json: &Json) -> Self {
        object_of(json)
    }

    /// The bytes of buffer view `view`, from `buffers`, the file's buffers in order.
    pub fn view<'a, B: AsRef<[u8]>>(
        &self,
        view: Option<usize>,
        buffers: &'a [B],
    ) -> Result<&'a [u8], Error> {
        let view = view
            .and_then(|view| self.buffer_views.get(view))
            .ok_or(Error::NoView)?;
        let buffer = view
            .buffer
            .and_then(|buffer| buffers.get(buffer))
            .ok_or(Error::NoBuffer)?
            .as_ref();
        let end = view
            .byte_offset
            .checked_add(view.byte_length)
            .ok_or(Error::ViewPastBuffer)?;
        buffer
            .get(view.byte_offset..end)
            .ok_or(Error::ViewPastBuffer)
    }

    /// The elements of accessor `index`, each within its buffer view, which is within its
    /// buffer in `buffers`.
    pub fn elements<'a, B: AsRef<[u8]>>(
        &self,
        index: Named,
        buffers: &'a [B],
    ) -> Result<Elements<'a>, Error> {
        let accessor = index
            .0
            .and_then(|index| self.accessors.get(index))
            .ok_or(Error::NoAccessor)?;
        if accessor.sparse.is_some() {
            return Err(Error::Sparse);
        }
        let component = Component::of(accessor.component_type).ok_or(Error::NoComponentType)?;
        let across = accessor.shape.ok_or(Error::NoShape)?.across();
        let view = self.view(accessor.buffer_view, buffers)?;
        let stride = accessor
            .buffer_view
            .and_then(|view| self.buffer_views.get(view))
            .map_or(0, |view| view.byte_stride);
        Elements::new(
            view.get(accessor.byte_offset..).ok_or(Error::PastView)?,
            accessor.count,
            stride,
            component,
            across,
            accessor.normalized,
        )
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Scene {
    /// The nodes it shows with all they hold, where it says.
    #[serde(deserialize_with = "indices_said")]
    pub nodes: Option<Vec<usize>>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Node {
    /// Its place, a column at a time, where it gives it whole.
    #[serde(deserialize_with = "as_said")]
    pub matrix: Option<[f64; 16]>,
    #[serde(deserialize_with = "as_said")]
    pub translation: Option<[f64; 3]>,
    /// A turn as a quaternion: x, y, z, w.
    #[serde(deserialize_with = "as_said")]
    pub rotation: Option<[f64; 4]>,
    #[serde(deserialize_with = "as_said")]
    pub scale: Option<[f64; 3]>,
    #[serde(deserialize_with = "indices_said")]
    pub children: Option<Vec<usize>>,
    #[serde(deserialize_with = "as_said")]
    pub mesh: Option<usize>,
    #[serde(deserialize_with = "as_said")]
    pub skin: Option<usize>,
    /// How much of each morph target its mesh has at rest.
    #[serde(deserialize_with = "as_said")]
    pub weights: Option<Vec<f64>>,
    #[serde(deserialize_with = "as_said")]
    pub camera: Option<usize>,
    #[serde(deserialize_with = "as_said")]
    pub name: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Mesh {
    #[serde(deserialize_with = "each_said")]
    pub primitives: Vec<Primitive>,
    /// How much of each morph target it has at rest, where its node does not say.
    #[serde(deserialize_with = "as_said")]
    pub weights: Option<Vec<f64>>,
    /// Optional mesh extras holding `targetNames` for named morph targets.
    #[serde(deserialize_with = "object_said")]
    pub extras: MeshExtras,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct MeshExtras {
    #[serde(deserialize_with = "as_said")]
    pub target_names: Option<Vec<String>>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Primitive {
    /// What its corners make: 4 triangles, 5 a strip of them, 6 a fan, and less, points and
    /// lines.
    #[serde(deserialize_with = "as_said")]
    pub mode: Option<u64>,
    #[serde(deserialize_with = "object_said")]
    pub attributes: Attributes,
    pub indices: Option<Named>,
    #[serde(deserialize_with = "as_said")]
    pub material: Option<usize>,
    #[serde(deserialize_with = "each_said")]
    pub targets: Vec<Morph>,
}

/// What a primitive's corners have, each in the accessor named.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Attributes {
    #[serde(rename = "POSITION")]
    pub position: Option<Named>,
    #[serde(rename = "NORMAL")]
    pub normal: Option<Named>,
    /// The first four bones that move each corner.
    #[serde(rename = "JOINTS_0")]
    pub joints: Option<Named>,
    /// How much each of those bones moves it.
    #[serde(rename = "WEIGHTS_0")]
    pub weights: Option<Named>,
    #[serde(rename = "COLOR_0")]
    pub color: Option<Named>,
    /// The rest, by name: among them each corner's places on a picture, `TEXCOORD_0` and on.
    #[serde(flatten)]
    rest: BTreeMap<String, Option<Named>>,
}

impl Attributes {
    /// Where each corner is on a picture, by which of its places that is.
    pub fn texcoord(&self, set: u64) -> Option<Named> {
        self.rest.get(&format!("TEXCOORD_{set}")).copied().flatten()
    }
}

/// A morph target: how far it takes each corner of its primitive.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Morph {
    #[serde(rename = "POSITION")]
    pub position: Option<Named>,
}

/// An accessor as something names it: by its number, where it names it by one. Named by
/// anything else, it is one that is missing, which is not the same as one not named.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Named(pub Option<usize>);

impl<'de> Deserialize<'de> for Named {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let told = Json::deserialize(deserializer)?;
        Ok(Self(told.as_u64().map(|index| index as usize)))
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Accessor {
    #[serde(deserialize_with = "as_said")]
    pub buffer_view: Option<usize>,
    #[serde(deserialize_with = "as_said")]
    pub byte_offset: usize,
    /// What each number is, as OpenGL numbers its kinds: 5126 a float ([`Component`]).
    #[serde(deserialize_with = "as_said")]
    pub component_type: u64,
    /// How many numbers an element is: none for a type that is not read.
    #[serde(rename = "type", deserialize_with = "text_said")]
    pub shape: Option<Shape>,
    #[serde(deserialize_with = "as_said")]
    pub count: usize,
    /// Whether its whole numbers are shares of the most they can hold.
    #[serde(deserialize_with = "as_said")]
    pub normalized: bool,
    /// What it changes of its view's numbers, which is not read: anything but `null`.
    pub sparse: Option<IgnoredAny>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct BufferView {
    #[serde(deserialize_with = "as_said")]
    pub buffer: Option<usize>,
    #[serde(deserialize_with = "as_said")]
    pub byte_offset: usize,
    #[serde(deserialize_with = "as_said")]
    pub byte_length: usize,
    /// How far apart its elements are, where that is more than an element's size.
    #[serde(deserialize_with = "as_said")]
    pub byte_stride: usize,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Buffer {
    /// Where its bytes are, or the bytes themselves: in a `.glb`, the first has none.
    #[serde(deserialize_with = "as_said")]
    pub uri: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Skin {
    /// The nodes that are its bones.
    #[serde(deserialize_with = "indices_said")]
    pub joints: Option<Vec<usize>>,
    /// Where each bone was when the mesh was bound to it, undone.
    pub inverse_bind_matrices: Option<Named>,
}

/// A field as said, or its default where what is said is not of its type.
pub fn as_said<'de, D: Deserializer<'de>, T: DeserializeOwned + Default>(
    deserializer: D,
) -> Result<T, D::Error> {
    Ok(serde_json::from_value(Json::deserialize(deserializer)?).unwrap_or_default())
}

/// A field said by name, as [`as_said`] reads one, but only from a text: a name read from
/// anything else, as from an object of one key (`{"STEP": null}`), is no name.
pub fn text_said<'de, D: Deserializer<'de>, T: DeserializeOwned + Default>(
    deserializer: D,
) -> Result<T, D::Error> {
    Ok(match Json::deserialize(deserializer)? {
        text @ Json::String(_) => serde_json::from_value(text).unwrap_or_default(),
        _ => T::default(),
    })
}

/// An object, each of its fields read on its own ([`object`]).
pub fn object_said<'de, D: Deserializer<'de>, T: DeserializeOwned + Default>(
    deserializer: D,
) -> Result<T, D::Error> {
    Ok(object(Json::deserialize(deserializer)?))
}

/// A list of objects, each read on its own ([`object`]): an item said otherwise is still one,
/// of its default. What is not a list is empty.
pub fn each_said<'de, D: Deserializer<'de>, T: DeserializeOwned + Default>(
    deserializer: D,
) -> Result<Vec<T>, D::Error> {
    Ok(match Json::deserialize(deserializer)? {
        Json::Array(items) => items.into_iter().map(object).collect(),
        _ => Vec::new(),
    })
}

/// What a list names by number, leaving out what it names otherwise: none where it is no list.
pub fn indices_said<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<usize>>, D::Error> {
    Ok(match Json::deserialize(deserializer)? {
        Json::Array(items) => Some(
            items
                .iter()
                .filter_map(Json::as_u64)
                .map(|index| index as usize)
                .collect(),
        ),
        _ => None,
    })
}

/// An object's fields, each read on its own. What is no object says none of them: a type
/// would otherwise read a list as its fields in order.
pub fn object<T: DeserializeOwned + Default>(value: Json) -> T {
    match value {
        Json::Object(_) => serde_json::from_value(value).unwrap_or_default(),
        _ => T::default(),
    }
}

/// [`object`], of JSON that is not given up to it.
pub fn object_of<T: DeserializeOwned + Default>(value: &Json) -> T {
    match value {
        Json::Object(_) => T::deserialize(value).unwrap_or_default(),
        _ => T::default(),
    }
}
