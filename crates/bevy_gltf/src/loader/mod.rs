mod extensions;
mod gltf_ext;

use std::{
    io::Error,
    path::{Path, PathBuf},
    sync::Arc,
};

#[cfg(feature = "bevy_animation")]
use bevy_animation::{prelude::*, AnimationTarget, AnimationTargetId};
use bevy_asset::{
    AssetLoadError, AssetLoader, AssetPath, Handle, LoadContext, ReadAssetBytesError, RenderAssetTransferPriority, RenderAssetUsages, io::Reader
};
use bevy_color::{Color, LinearRgba};
use bevy_core_pipeline::prelude::Camera3d;
use bevy_ecs::{
    entity::{Entity, EntityHashMap},
    hierarchy::ChildSpawner,
    name::Name,
    world::World,
};
use bevy_image::{
    CompressedImageFormats, Image, ImageLoaderSettings, ImageSampler, ImageSamplerDescriptor,
    ImageType, TextureError,
};
use bevy_math::{Mat4, Vec3};
use bevy_mesh::{
    morph::{MeshMorphWeights, MorphTargetImage, MorphWeights},
    skinning::{SkinnedMesh, SkinnedMeshInverseBindposes},
    Indices, Mesh, MeshVertexAttribute, PrimitiveTopology,
};
#[cfg(feature = "pbr_transmission_textures")]
use bevy_pbr::UvChannel;
use bevy_pbr::{
    DirectionalLight, MeshMaterial3d, PointLight, SpotLight, StandardMaterial, MAX_JOINTS,
};
use bevy_platform::collections::{HashMap, HashSet};
use bevy_render::{
    camera::{Camera, OrthographicProjection, PerspectiveProjection, Projection, ScalingMode},
    mesh::Mesh3d,
    primitives::Aabb,
    render_resource::Face,
    view::Visibility,
};
use bevy_scene::Scene;
// #[cfg(not(target_arch = "wasm32"))]
// use bevy_tasks::IoTaskPool;
use bevy_transform::components::Transform;

use gltf::{
    accessor::Iter,
    image::Source,
    mesh::{util::ReadIndices, Mode},
    Document, Material, Node, Semantic,
};

use serde::{Deserialize, Serialize};
#[cfg(feature = "bevy_animation")]
use smallvec::SmallVec;

use thiserror::Error;
use tracing::{error, info_span, warn};

use crate::{
    vertex_attributes::{convert_attribute, morph_targets, position_bounds},
    Gltf, GltfAssetLabel, GltfExtras, GltfMaterialExtras, GltfMaterialName, GltfMeshExtras,
    GltfNode, GltfSceneExtras, GltfSkin,
};

#[cfg(feature = "bevy_animation")]
use self::gltf_ext::scene::collect_path;
use self::{
    extensions::{AnisotropyExtension, ClearcoatExtension, SpecularExtension},
    gltf_ext::{
        check_for_cycles, get_linear_textures,
        material::{
            alpha_mode, material_label, needs_tangents, uv_channel,
            warn_on_differing_texture_transforms,
        },
        mesh::{primitive_name, primitive_topology},
        scene::{node_name, node_transform},
        texture::{texture_handle, texture_sampler, texture_transform_to_affine2},
    },
};

/// An error that occurs when loading a glTF file.
#[derive(Error, Debug)]
pub enum GltfError {
    /// Unsupported primitive mode.
    #[error("unsupported primitive mode")]
    UnsupportedPrimitive {
        /// The primitive mode.
        mode: Mode,
    },
    /// Invalid glTF file.
    #[error("invalid glTF file: {0}")]
    Gltf(#[from] gltf::Error),
    /// Binary blob is missing.
    #[error("binary blob is missing")]
    MissingBlob,
    /// Decoding the base64 mesh data failed.
    #[error("failed to decode base64 mesh data")]
    Base64Decode(#[from] base64::DecodeError),
    /// Unsupported buffer format.
    #[error("unsupported buffer format")]
    BufferFormatUnsupported,
    /// Invalid image mime type.
    #[error("invalid image mime type: {0}")]
    #[from(ignore)]
    InvalidImageMimeType(String),
    /// Error when loading a texture. Might be due to a disabled image file format feature.
    #[error("You may need to add the feature for the file format: {0}")]
    ImageError(#[from] TextureError),
    /// Failed to read bytes from an asset path.
    #[error("failed to read bytes from an asset path: {0}")]
    ReadAssetBytesError(#[from] ReadAssetBytesError),
    /// Failed to load asset from an asset path.
    #[error("failed to load asset from an asset path: {0}")]
    AssetLoadError(#[from] AssetLoadError),
    /// Missing sampler for an animation.
    #[error("Missing sampler for animation {0}")]
    #[from(ignore)]
    MissingAnimationSampler(usize),
    /// An accessor's data is in a draco stream, which this loader does not decode.
    #[error("accessor {0} has no data: its geometry is KHR_draco_mesh_compression, not decoded")]
    #[from(ignore)]
    DracoCompressed(usize),
    /// Failed to generate tangents.
    #[error("failed to generate tangents: {0}")]
    GenerateTangentsError(#[from] bevy_mesh::GenerateTangentsError),
    /// Failed to generate morph targets.
    #[error("failed to generate morph targets: {0}")]
    MorphTarget(#[from] bevy_mesh::morph::MorphBuildError),
    /// Circular children in Nodes
    #[error("GLTF model must be a tree, found cycle instead at node indices: {0:?}")]
    #[from(ignore)]
    CircularChildren(String),
    /// Failed to load a file.
    #[error("failed to load file: {0}")]
    Io(#[from] Error),
}

/// Resolves a relative `uri` from within a glTF file against the directory holding that file.
///
/// See [`GltfLoader::uri_resolver`].
pub type GltfUriResolver = Arc<dyn Fn(&Path, &str) -> PathBuf + Send + Sync>;

pub(crate) fn resolve_uri(
    resolver: Option<&GltfUriResolver>,
    parent_path: &Path,
    uri: &str,
) -> PathBuf {
    match resolver {
        Some(resolve) => resolve(parent_path, uri),
        None => parent_path.join(uri),
    }
}

/// The settings the loader gives an image a glTF references by uri.
pub struct GltfImageSettings {
    /// Colour (sRGB) or data (linear), from how the glTF's materials use the image.
    pub is_srgb: bool,
    /// The sampler of the glTF texture.
    pub sampler: ImageSamplerDescriptor,
    /// The usages of the load, [`GltfLoaderSettings::load_materials`].
    pub asset_usage: RenderAssetUsages,
}

/// Names the asset path of an image a glTF references by uri, from the path its uri resolved to
/// and the settings it loads with.
///
/// See [`GltfLoader::image_path`].
pub type GltfImagePath = Arc<dyn Fn(PathBuf, &GltfImageSettings) -> PathBuf + Send + Sync>;

#[derive(Clone, Copy)]
pub(crate) struct GltfUris<'a> {
    pub(crate) resolver: Option<&'a GltfUriResolver>,
    pub(crate) image_path: Option<&'a GltfImagePath>,
    pub(crate) linear_textures: &'a HashSet<usize>,
    pub(crate) asset_usage: RenderAssetUsages,
}

impl GltfUris<'_> {
    /// `load_image` loads the image at this path and `texture_handle` names it there for a
    /// material: both must take the path from here.
    pub(crate) fn image(
        &self,
        texture: &gltf::Texture<'_>,
        parent_path: &Path,
        uri: &str,
    ) -> PathBuf {
        let path = resolve_uri(self.resolver, parent_path, uri);
        let Some(image_path) = self.image_path else {
            return path;
        };
        image_path(
            path,
            &GltfImageSettings {
                is_srgb: !self.linear_textures.contains(&texture.index()),
                sampler: texture_sampler(texture),
                asset_usage: self.asset_usage,
            },
        )
    }
}

/// Loads glTF files with all of their data as their corresponding bevy representations.
pub struct GltfLoader {
    /// List of compressed image formats handled by the loader.
    pub supported_compressed_formats: CompressedImageFormats,
    /// Resolves the relative `uri` references a glTF makes to its images and buffers.
    ///
    /// Defaults to [`Path::join`], which leaves any `.`/`..` segments in place for the
    /// [`AssetReader`](bevy_asset::io::AssetReader) to interpret. Override it when the asset path
    /// carries a prefix that must not be traversed - an asset source addressing a virtual
    /// namespace cannot express that through [`Path::join`] alone, since `join` treats every
    /// leading component as an ordinary directory.
    pub uri_resolver: Option<GltfUriResolver>,
    /// Names the asset path of each image a glTF references by uri, after `uri_resolver`.
    ///
    /// An asset path holds one asset, with the settings of its first load, so two glTFs that
    /// reference one image file with different settings share the first one's image unless
    /// this gives each set of settings a path of its own. Defaults to the resolved path.
    pub image_path: Option<GltfImagePath>,
    /// Custom vertex attributes that will be recognized when loading a glTF file.
    ///
    /// Keys must be the attribute names as found in the glTF data, which must start with an underscore.
    /// See [this section of the glTF specification](https://registry.khronos.org/glTF/specs/2.0/glTF-2.0.html#meshes-overview)
    /// for additional details on custom attributes.
    pub custom_vertex_attributes: HashMap<Box<str>, MeshVertexAttribute>,
}

/// Specifies optional settings for processing gltfs at load time. By default, all recognized contents of
/// the gltf will be loaded.
///
/// # Example
///
/// To load a gltf but exclude the cameras, replace a call to `asset_server.load("my.gltf")` with
/// ```no_run
/// # use bevy_asset::{AssetServer, Handle};
/// # use bevy_gltf::*;
/// # let asset_server: AssetServer = panic!();
/// let gltf_handle: Handle<Gltf> = asset_server.load_with_settings(
///     "my.gltf",
///     |s: &mut GltfLoaderSettings| {
///         s.load_cameras = false;
///     }
/// );
/// ```
#[derive(Serialize, Deserialize)]
pub struct GltfLoaderSettings {
    /// If empty, the gltf mesh nodes will be skipped.
    ///
    /// Otherwise, nodes will be loaded and retained in RAM/VRAM according to the active flags.
    pub load_meshes: RenderAssetUsages,
    /// If empty, the gltf materials will be skipped.
    ///
    /// Otherwise, materials will be loaded and retained in RAM/VRAM according to the active flags.
    pub load_materials: RenderAssetUsages,
    /// If true, the loader will spawn cameras for gltf camera nodes.
    pub load_cameras: bool,
    /// If true, the loader will spawn lights for gltf light nodes.
    pub load_lights: bool,
    /// If true, the loader will include the root of the gltf root node.
    pub include_source: bool,
    /// force immediate upload for the meshes/textures in this gltf
    pub transfer_priority: RenderAssetTransferPriority,
}

impl Default for GltfLoaderSettings {
    fn default() -> Self {
        Self {
            load_meshes: RenderAssetUsages::default(),
            load_materials: RenderAssetUsages::default(),
            load_cameras: true,
            load_lights: true,
            include_source: false,
            transfer_priority: RenderAssetTransferPriority::default(),
        }
    }
}

impl AssetLoader for GltfLoader {
    type Asset = Gltf;
    type Settings = GltfLoaderSettings;
    type Error = GltfError;
    async fn load(
        &self,
        reader: &mut dyn Reader,
        settings: &GltfLoaderSettings,
        load_context: &mut LoadContext<'_>,
    ) -> Result<Gltf, Self::Error> {
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).await?;

        load_gltf(self, &bytes, load_context, settings).await
    }

    fn extensions(&self) -> &[&str] {
        &["gltf", "glb"]
    }
}

/// Parses and validates a glTF.
///
/// - The gltf crate only allows a required `EXT_texture_webp` behind its own feature, which reads
///   the extension into a typed field that overrides `source`; this loader reads the extension's
///   image itself (`prefer_extension_sources`). The crate doesn't know `KHR_mesh_quantization`,
///   which this loader dequantizes. Validation reports every error, so when those are the only
///   ones the rest of the document validated and it is parsed again without validation.
/// - An accessor with neither a bufferView nor sparse data is zero-filled (the spec allows it;
///   blender exports morph targets like this), unless a `KHR_draco_mesh_compression` primitive
///   reads it (its indices or an attribute): then the data is in a draco stream this loader
///   cannot decode, and the load fails with an error naming the extension. The host repairs
///   such a file by decoding those primitives and reloads it; a file that only lists the
///   extension has nothing to decode, so its accessors stay zero-filled.
fn parse_gltf(bytes: &[u8]) -> Result<gltf::Gltf, GltfError> {
    use gltf::json::validation::Error;
    const HANDLED_REQUIRED: [&str; 2] = ["EXT_texture_webp", "KHR_mesh_quantization"];
    let gltf = match gltf::Gltf::from_slice(bytes) {
        Ok(gltf) => gltf,
        Err(gltf::Error::Validation(errors))
            if errors.iter().all(|(path, error)| {
                matches!(error, Error::Unsupported)
                    && path.0.starts_with("extensionsRequired[")
                    && HANDLED_REQUIRED
                        .iter()
                        .any(|ext| path.0.ends_with(&format!(" = \"{ext}\"")))
            }) =>
        {
            gltf::Gltf::from_slice_without_validation(bytes)?
        }
        Err(e) => return Err(e.into()),
    };
    const DRACO: &str = "KHR_draco_mesh_compression";
    if gltf.document.extensions_used().any(|ext| ext == DRACO) {
        if let Some(accessor) = gltf
            .document
            .meshes()
            .flat_map(|mesh| mesh.primitives())
            .filter(|primitive| primitive.extension_value(DRACO).is_some())
            .flat_map(|primitive| {
                let attributes = primitive.attributes().map(|(_, accessor)| accessor);
                primitive.indices().into_iter().chain(attributes)
            })
            .find(|accessor| accessor.view().is_none() && accessor.sparse().is_none())
        {
            return Err(GltfError::DracoCompressed(accessor.index()));
        }
    }
    Ok(gltf)
}

/// The node an animation channel animates, or why the channel is skipped. The gltf crate
/// validates none of what is checked here, and its channel reader panics on each of these:
/// - a target path it does not know (`Target::property` unwraps it);
/// - a sampler input other than float scalars, or an output whose type does not fit the path
///   (`read_outputs` hits `unreachable!` for a rotation or weights of another component type;
///   a translation or scale read from an accessor of another type reads past each element);
/// - a bufferView `byteStride` smaller than the accessor's element (`[f32; 3]::from_slice`
///   asserts on the short slice);
/// - a `count` that reads past the bufferView: gltf's unchecked arithmetic can wrap it to an
///   empty read, so the reader yields fewer values than `count`;
/// - fewer output values than keyframes (the loader indexes the first value of a single
///   keyframe);
/// - an output with no bufferView and more values than the keyframes use: gltf zero-fills it,
///   collecting `count` zeros, so a huge count overflows the allocation.
///
/// A `KHR_animation_pointer` channel animates the property a JSON pointer names (a material's
/// emissive, a camera's fov), not a node; `bevy_animation` only drives an entity's components.
#[cfg(feature = "bevy_animation")]
fn animated_node<'a>(
    document: &'a Document,
    channel: &gltf::animation::Channel<'a>,
) -> Result<Node<'a>, String> {
    use gltf::{
        accessor::{Accessor, DataType, Dimensions},
        animation::{Interpolation, Property},
        json::validation::Checked,
    };
    let json_target = &document.as_json().animations[channel.animation().index()].channels
        [channel.index()]
        .target;
    if matches!(json_target.path, Checked::Invalid) {
        return Err("unknown target path".into());
    }
    let target = channel.target();
    let property = target.property();
    if property == Property::Pointer {
        return Err(format!(
            "KHR_animation_pointer to {} (only node transforms and morph weights are animated)",
            target.animation_pointer().unwrap_or("(no pointer)")
        ));
    }
    let node = target.node_opt().ok_or("no target node")?;

    let sampler = channel.sampler();
    let (input, output) = (sampler.input(), sampler.output());
    let describe = |accessor: &Accessor| {
        format!(
            "accessor {} ({:?} {:?})",
            accessor.index(),
            accessor.dimensions(),
            accessor.data_type()
        )
    };
    if input.dimensions() != Dimensions::Scalar || input.data_type() != DataType::F32 {
        return Err(format!("input {} is not float scalars", describe(&input)));
    }
    // rotations and weights may also be normalized integers (KHR_mesh_quantization)
    let (dimensions, integers) = match property {
        Property::Translation | Property::Scale => (Dimensions::Vec3, false),
        Property::Rotation => (Dimensions::Vec4, true),
        Property::MorphTargetWeights => (Dimensions::Scalar, true),
        Property::Pointer => unreachable!("skipped above"),
    };
    let data_type_fits = match output.data_type() {
        DataType::F32 => true,
        DataType::I8 | DataType::U8 | DataType::I16 | DataType::U16 => integers,
        DataType::U32 => false,
    };
    if output.dimensions() != dimensions || !data_type_fits {
        return Err(format!(
            "output {} does not fit a {property:?} target",
            describe(&output)
        ));
    }
    // gltf reads `count` elements of `size` bytes, `byteStride` apart, from `offset` in a view,
    // and computes where they end unchecked: a huge count wraps to a short or empty read
    for accessor in [&input, &output] {
        let sparse = accessor.sparse();
        let reads = [
            accessor
                .view()
                .map(|view| (view, accessor.offset(), accessor.count(), accessor.size())),
            sparse.as_ref().map(|sparse| {
                let indices = sparse.indices();
                let size = indices.index_type().size();
                (indices.view(), indices.offset(), sparse.count(), size)
            }),
            sparse.as_ref().map(|sparse| {
                let values = sparse.values();
                (values.view(), values.offset(), sparse.count(), accessor.size())
            }),
        ];
        for (view, offset, count, size) in reads.into_iter().flatten() {
            let stride = view.stride().unwrap_or(size);
            if stride < size {
                return Err(format!(
                    "{} has a byteStride shorter than its element",
                    describe(accessor)
                ));
            }
            let end = match count.checked_sub(1) {
                None => Some(offset),
                Some(last) => stride
                    .checked_mul(last)
                    .and_then(|bytes| bytes.checked_add(size))
                    .and_then(|bytes| bytes.checked_add(offset)),
            };
            if end.is_none_or(|end| end > view.length()) {
                return Err(format!(
                    "{} reads past its bufferView",
                    describe(accessor)
                ));
            }
        }
    }
    let values_per_keyframe = match sampler.interpolation() {
        // an in-tangent, the value and an out-tangent
        Interpolation::CubicSpline => 3,
        Interpolation::Linear | Interpolation::Step => 1,
    };
    let keyframes = input.count();
    let values = keyframes.saturating_mul(values_per_keyframe);
    if output.count() < values {
        return Err(format!(
            "output {} has {} values for {keyframes} keyframes",
            describe(&output),
            output.count()
        ));
    }
    // an output with no bufferView is zero-filled: gltf yields `count` zeros whatever the
    // count, so it is capped at what the keyframes can use
    let targets = match property {
        Property::MorphTargetWeights => bevy_mesh::morph::MAX_MORPH_WEIGHTS,
        _ => 1,
    };
    if output.view().is_none() && output.count() > values.saturating_mul(targets) {
        return Err(format!(
            "output {} has no bufferView and {} values for {keyframes} keyframes",
            describe(&output),
            output.count()
        ));
    }
    Ok(node)
}

/// Loads an entire glTF file.
async fn load_gltf<'a, 'b, 'c>(
    loader: &GltfLoader,
    bytes: &'a [u8],
    load_context: &'b mut LoadContext<'c>,
    settings: &'b GltfLoaderSettings,
) -> Result<Gltf, GltfError> {
    let gltf = prefer_extension_sources(parse_gltf(bytes)?);

    let file_name = load_context
        .asset_path()
        .path()
        .to_str()
        .ok_or(GltfError::Gltf(gltf::Error::Io(Error::new(
            std::io::ErrorKind::InvalidInput,
            "Gltf file name invalid",
        ))))?
        .to_string();
    let buffer_data = load_buffers(&gltf, load_context, loader.uri_resolver.as_ref()).await?;

    let linear_textures = get_linear_textures(&gltf.document);
    let uris = GltfUris {
        resolver: loader.uri_resolver.as_ref(),
        image_path: loader.image_path.as_ref(),
        linear_textures: &linear_textures,
        asset_usage: settings.load_materials,
    };

    #[cfg(feature = "bevy_animation")]
    let paths = {
        let mut paths = HashMap::<usize, (usize, Vec<Name>)>::default();
        for scene in gltf.scenes() {
            for node in scene.nodes() {
                let root_index = node.index();
                collect_path(&node, &[], &mut paths, root_index, &mut HashSet::default());
            }
        }
        paths
    };

    #[cfg(feature = "bevy_animation")]
    let (animations, named_animations, animation_roots) = {
        use bevy_animation::{animated_field, animation_curves::*, gltf_curves::*, VariableCurve};
        use bevy_math::{
            curve::{ConstantCurve, Interval, UnevenSampleAutoCurve},
            Quat, Vec4,
        };
        use gltf::animation::util::ReadOutputs;
        let mut animations = vec![];
        let mut named_animations = <HashMap<_, _>>::default();
        let mut animation_roots = <HashSet<_>>::default();
        for animation in gltf.animations() {
            let mut animation_clip = AnimationClip::default();
            // channels skipped, warned of once for the animation: how many, and the first
            let mut skipped = 0;
            let mut first_skipped = None;
            for (channel_index, channel) in animation.channels().enumerate() {
                let node = match animated_node(&gltf.document, &channel) {
                    Ok(node) => node,
                    Err(reason) => {
                        skipped += 1;
                        first_skipped.get_or_insert((channel_index, reason));
                        continue;
                    }
                };
                let interpolation = channel.sampler().interpolation();
                let reader = channel.reader(|buffer| Some(&buffer_data[buffer.index()]));
                let keyframe_timestamps: Vec<f32> = if let Some(inputs) = reader.read_inputs() {
                    match inputs {
                        Iter::Standard(times) => times.collect(),
                        Iter::Sparse(_) => {
                            warn!("Sparse accessor not supported for animation sampler input");
                            continue;
                        }
                    }
                } else {
                    warn!("Animations without a sampler input are not supported");
                    return Err(GltfError::MissingAnimationSampler(animation.index()));
                };

                if keyframe_timestamps.is_empty() {
                    warn!("Tried to load animation with no keyframe timestamps");
                    continue;
                }

                let maybe_curve: Option<VariableCurve> = if let Some(outputs) =
                    reader.read_outputs()
                {
                    match outputs {
                        ReadOutputs::Translations(tr) => {
                            let translation_property = animated_field!(Transform::translation);
                            let translations: Vec<Vec3> = tr.map(Vec3::from).collect();
                            if keyframe_timestamps.len() == 1 {
                                Some(VariableCurve::new(AnimatableCurve::new(
                                    translation_property,
                                    ConstantCurve::new(Interval::EVERYWHERE, translations[0]),
                                )))
                            } else {
                                match interpolation {
                                    gltf::animation::Interpolation::Linear => {
                                        UnevenSampleAutoCurve::new(
                                            keyframe_timestamps.into_iter().zip(translations),
                                        )
                                        .ok()
                                        .map(|curve| {
                                            VariableCurve::new(AnimatableCurve::new(
                                                translation_property,
                                                curve,
                                            ))
                                        })
                                    }
                                    gltf::animation::Interpolation::Step => {
                                        SteppedKeyframeCurve::new(
                                            keyframe_timestamps.into_iter().zip(translations),
                                        )
                                        .ok()
                                        .map(|curve| {
                                            VariableCurve::new(AnimatableCurve::new(
                                                translation_property,
                                                curve,
                                            ))
                                        })
                                    }
                                    gltf::animation::Interpolation::CubicSpline => {
                                        CubicKeyframeCurve::new(keyframe_timestamps, translations)
                                            .ok()
                                            .map(|curve| {
                                                VariableCurve::new(AnimatableCurve::new(
                                                    translation_property,
                                                    curve,
                                                ))
                                            })
                                    }
                                }
                            }
                        }
                        ReadOutputs::Rotations(rots) => {
                            let rotation_property = animated_field!(Transform::rotation);
                            let rotations: Vec<Quat> =
                                rots.into_f32().map(Quat::from_array).collect();
                            if keyframe_timestamps.len() == 1 {
                                Some(VariableCurve::new(AnimatableCurve::new(
                                    rotation_property,
                                    ConstantCurve::new(Interval::EVERYWHERE, rotations[0]),
                                )))
                            } else {
                                match interpolation {
                                    gltf::animation::Interpolation::Linear => {
                                        UnevenSampleAutoCurve::new(
                                            keyframe_timestamps.into_iter().zip(rotations),
                                        )
                                        .ok()
                                        .map(|curve| {
                                            VariableCurve::new(AnimatableCurve::new(
                                                rotation_property,
                                                curve,
                                            ))
                                        })
                                    }
                                    gltf::animation::Interpolation::Step => {
                                        SteppedKeyframeCurve::new(
                                            keyframe_timestamps.into_iter().zip(rotations),
                                        )
                                        .ok()
                                        .map(|curve| {
                                            VariableCurve::new(AnimatableCurve::new(
                                                rotation_property,
                                                curve,
                                            ))
                                        })
                                    }
                                    gltf::animation::Interpolation::CubicSpline => {
                                        CubicRotationCurve::new(
                                            keyframe_timestamps,
                                            rotations.into_iter().map(Vec4::from),
                                        )
                                        .ok()
                                        .map(|curve| {
                                            VariableCurve::new(AnimatableCurve::new(
                                                rotation_property,
                                                curve,
                                            ))
                                        })
                                    }
                                }
                            }
                        }
                        ReadOutputs::Scales(scale) => {
                            let scale_property = animated_field!(Transform::scale);
                            let scales: Vec<Vec3> = scale.map(Vec3::from).collect();
                            if keyframe_timestamps.len() == 1 {
                                Some(VariableCurve::new(AnimatableCurve::new(
                                    scale_property,
                                    ConstantCurve::new(Interval::EVERYWHERE, scales[0]),
                                )))
                            } else {
                                match interpolation {
                                    gltf::animation::Interpolation::Linear => {
                                        UnevenSampleAutoCurve::new(
                                            keyframe_timestamps.into_iter().zip(scales),
                                        )
                                        .ok()
                                        .map(|curve| {
                                            VariableCurve::new(AnimatableCurve::new(
                                                scale_property,
                                                curve,
                                            ))
                                        })
                                    }
                                    gltf::animation::Interpolation::Step => {
                                        SteppedKeyframeCurve::new(
                                            keyframe_timestamps.into_iter().zip(scales),
                                        )
                                        .ok()
                                        .map(|curve| {
                                            VariableCurve::new(AnimatableCurve::new(
                                                scale_property,
                                                curve,
                                            ))
                                        })
                                    }
                                    gltf::animation::Interpolation::CubicSpline => {
                                        CubicKeyframeCurve::new(keyframe_timestamps, scales)
                                            .ok()
                                            .map(|curve| {
                                                VariableCurve::new(AnimatableCurve::new(
                                                    scale_property,
                                                    curve,
                                                ))
                                            })
                                    }
                                }
                            }
                        }
                        ReadOutputs::MorphTargetWeights(weights) => {
                            let weights: Vec<f32> = weights.into_f32().collect();
                            if keyframe_timestamps.len() == 1 {
                                #[expect(
                                    clippy::unnecessary_map_on_constructor,
                                    reason = "While the mapping is unnecessary, it is much more readable at this level of indentation. Additionally, mapping makes it more consistent with the other branches."
                                )]
                                Some(ConstantCurve::new(Interval::EVERYWHERE, weights))
                                    .map(WeightsCurve)
                                    .map(VariableCurve::new)
                            } else {
                                match interpolation {
                                    gltf::animation::Interpolation::Linear => {
                                        WideLinearKeyframeCurve::new(keyframe_timestamps, weights)
                                            .ok()
                                            .map(WeightsCurve)
                                            .map(VariableCurve::new)
                                    }
                                    gltf::animation::Interpolation::Step => {
                                        WideSteppedKeyframeCurve::new(keyframe_timestamps, weights)
                                            .ok()
                                            .map(WeightsCurve)
                                            .map(VariableCurve::new)
                                    }
                                    gltf::animation::Interpolation::CubicSpline => {
                                        WideCubicKeyframeCurve::new(keyframe_timestamps, weights)
                                            .ok()
                                            .map(WeightsCurve)
                                            .map(VariableCurve::new)
                                    }
                                }
                            }
                        }
                    }
                } else {
                    warn!("Animations without a sampler output are not supported");
                    return Err(GltfError::MissingAnimationSampler(animation.index()));
                };

                let Some(curve) = maybe_curve else {
                    warn!(
                        "Invalid keyframe data for node {}; curve could not be constructed",
                        node.index()
                    );
                    continue;
                };

                if let Some((root_index, path)) = paths.get(&node.index()) {
                    animation_roots.insert(*root_index);
                    animation_clip.add_variable_curve_to_target(
                        AnimationTargetId::from_names(path.iter()),
                        curve,
                    );
                } else {
                    warn!(
                        "Animation ignored for node {}: part of its hierarchy is missing a name",
                        node.index()
                    );
                }
            }
            if let Some((channel_index, reason)) = first_skipped {
                warn!(
                    "{}: animation {} skips {skipped} of {} channel(s), the rest still play; \
                    the first, channel {channel_index}: {reason}",
                    load_context.asset_path(),
                    animation.index(),
                    animation.channels().count(),
                );
            }
            let handle = load_context.add_labeled_asset(
                GltfAssetLabel::Animation(animation.index()).to_string(),
                animation_clip,
            );
            if let Some(name) = animation.name() {
                named_animations.insert(name.into(), handle.clone());
            }
            animations.push(handle);
        }
        (animations, named_animations, animation_roots)
    };

    // We collect handles to ensure loaded images from paths are not unloaded before they are used elsewhere
    // in the loader. This prevents "reloads", but it also prevents dropping the is_srgb context on reload.
    //
    // In theory we could store a mapping between texture.index() and handle to use
    // later in the loader when looking up handles for materials. However this would mean
    // that the material's load context would no longer track those images as dependencies.
    let mut _texture_handles = Vec::new();
    // if gltf.textures().len() == 1 || cfg!(target_arch = "wasm32") {
    for texture in gltf.textures() {
        let parent_path = load_context.path().parent().unwrap();
        let image = load_image(
            texture,
            &buffer_data,
            &linear_textures,
            load_context.asset_path(),
            parent_path,
            uris,
            loader.supported_compressed_formats,
            settings.load_materials,
            settings.transfer_priority,
        )?;
        image.process_loaded_texture(load_context, &mut _texture_handles);
    }
    // } else {
    //     #[cfg(not(target_arch = "wasm32"))]
    //     IoTaskPool::get()
    //         .scope(|scope| {
    //             gltf.textures().for_each(|gltf_texture| {
    //                 let parent_path = load_context.path().parent().unwrap();
    //                 let linear_textures = &linear_textures;
    //                 let buffer_data = &buffer_data;
    //                 scope.spawn(async move {
    //                     load_image(
    //                         gltf_texture,
    //                         buffer_data,
    //                         linear_textures,
    //                         parent_path,
    //                         loader.supported_compressed_formats,
    //                         settings.load_materials,
    //                     )
    //                     .await
    //                 });
    //             });
    //         })
    //         .into_iter()
    //         .for_each(|result| match result {
    //             Ok(image) => {
    //                 image.process_loaded_texture(load_context, &mut _texture_handles);
    //             }
    //             Err(err) => {
    //                 warn!("Error loading glTF texture: {}", err);
    //             }
    //         });
    // }

    let mut materials = vec![];
    let mut named_materials = <HashMap<_, _>>::default();
    // Only include materials in the output if they're set to be retained in the MAIN_WORLD and/or RENDER_WORLD by the load_materials flag
    if !settings.load_materials.is_empty() {
        // NOTE: materials must be loaded after textures because image load() calls will happen before load_with_settings, preventing is_srgb from being set properly
        for material in gltf.materials() {
            let handle = load_material(
                &material,
                load_context,
                &gltf.document,
                false,
                uris,
            );
            if let Some(name) = material.name() {
                named_materials.insert(name.into(), handle.clone());
            }
            materials.push(handle);
        }
    }
    let mut meshes = vec![];
    let mut named_meshes = <HashMap<_, _>>::default();
    let mut meshes_on_skinned_nodes = <HashSet<_>>::default();
    let mut meshes_on_non_skinned_nodes = <HashSet<_>>::default();
    for gltf_node in gltf.nodes() {
        if gltf_node.skin().is_some() {
            if let Some(mesh) = gltf_node.mesh() {
                meshes_on_skinned_nodes.insert(mesh.index());
            }
        } else if let Some(mesh) = gltf_node.mesh() {
            meshes_on_non_skinned_nodes.insert(mesh.index());
        }
    }
    for gltf_mesh in gltf.meshes() {
        let mut primitives = vec![];
        for primitive in gltf_mesh.primitives() {
            let primitive_label = GltfAssetLabel::Primitive {
                mesh: gltf_mesh.index(),
                primitive: primitive.index(),
            };
            let primitive_topology = primitive_topology(primitive.mode())?;

            let mut mesh = Mesh::new(primitive_topology, settings.load_meshes);

            // Read vertex attributes
            for (semantic, accessor) in primitive.attributes() {
                if [Semantic::Joints(0), Semantic::Weights(0)].contains(&semantic) {
                    if !meshes_on_skinned_nodes.contains(&gltf_mesh.index()) {
                        warn!(
                        "Ignoring attribute {:?} for skinned mesh {} used on non skinned nodes (NODE_SKINNED_MESH_WITHOUT_SKIN)",
                        semantic,
                        primitive_label
                    );
                        continue;
                    } else if meshes_on_non_skinned_nodes.contains(&gltf_mesh.index()) {
                        error!("Skinned mesh {} used on both skinned and non skin nodes, this is likely to cause an error (NODE_SKINNED_MESH_WITHOUT_SKIN)", primitive_label);
                    }
                }
                match convert_attribute(
                    semantic,
                    accessor,
                    &buffer_data,
                    &loader.custom_vertex_attributes,
                ) {
                    Ok((attribute, values)) => mesh.insert_attribute(attribute, values),
                    Err(err) => warn!("{}", err),
                }
            }

            // Read vertex indices
            let reader = primitive.reader(|buffer| Some(buffer_data[buffer.index()].as_slice()));
            if let Some(indices) = reader.read_indices() {
                mesh.insert_indices(match indices {
                    ReadIndices::U8(is) => Indices::U16(is.map(|x| x as u16).collect()),
                    ReadIndices::U16(is) => Indices::U16(is.collect()),
                    ReadIndices::U32(is) => Indices::U32(is.collect()),
                });
            };

            if primitive.morph_targets().len() != 0 {
                match morph_targets(&primitive, &buffer_data, mesh.count_vertices()) {
                    Ok(targets) => {
                        let morph_targets_label = GltfAssetLabel::MorphTarget {
                            mesh: gltf_mesh.index(),
                            primitive: primitive.index(),
                        };
                        let morph_target_image = MorphTargetImage::new(
                            targets.into_iter().map(Vec::into_iter),
                            mesh.count_vertices(),
                            settings.load_meshes,
                            settings.transfer_priority,
                        )?;
                        let handle = load_context.add_labeled_asset(
                            morph_targets_label.to_string(),
                            morph_target_image.0,
                        );

                        mesh.set_morph_targets(handle);
                        let extras = gltf_mesh.extras().as_ref();
                        if let Some(names) = extras.and_then(|extras| {
                            serde_json::from_str::<MorphTargetNames>(extras.get()).ok()
                        }) {
                            mesh.set_morph_target_names(names.target_names);
                        }
                    }
                    Err(err) => {
                        warn!("Ignoring morph targets of {primitive_label}: {err}");
                    }
                }
            }

            if mesh.attribute(Mesh::ATTRIBUTE_NORMAL).is_none()
                && matches!(mesh.primitive_topology(), PrimitiveTopology::TriangleList)
            {
                tracing::debug!("Automatically calculating missing vertex normals for geometry.");
                let vertex_count_before = mesh.count_vertices();
                mesh.duplicate_vertices();
                mesh.compute_flat_normals();
                let vertex_count_after = mesh.count_vertices();
                if vertex_count_before != vertex_count_after {
                    tracing::debug!("Missing vertex normals in indexed geometry, computing them as flat. Vertex count increased from {} to {}", vertex_count_before, vertex_count_after);
                } else {
                    tracing::debug!(
                        "Missing vertex normals in indexed geometry, computing them as flat."
                    );
                }
            }

            // `convert_attribute` already read the tangents, dequantizing them when quantized
            if mesh.attribute(Mesh::ATTRIBUTE_TANGENT).is_none()
                && mesh.attribute(Mesh::ATTRIBUTE_NORMAL).is_some()
                && needs_tangents(&primitive.material())
            {
                tracing::debug!(
                    "Missing vertex tangents for {}, computing them using the mikktspace algorithm. Consider using a tool such as Blender to pre-compute the tangents.", file_name
                );

                let generate_tangents_span = info_span!("generate_tangents", name = file_name);

                generate_tangents_span.in_scope(|| {
                    if let Err(err) = mesh.generate_tangents() {
                        warn!(
                            "Failed to generate vertex tangents using the mikktspace algorithm: {}",
                            err
                        );
                    }
                });
            }

            mesh.transfer_priority = settings.transfer_priority;
            let mesh_handle = load_context.add_labeled_asset(primitive_label.to_string(), mesh);
            primitives.push(super::GltfPrimitive::new(
                &gltf_mesh,
                &primitive,
                mesh_handle,
                primitive
                    .material()
                    .index()
                    .and_then(|i| materials.get(i).cloned()),
                primitive.extras().as_deref().map(GltfExtras::from),
                primitive
                    .material()
                    .extras()
                    .as_deref()
                    .map(GltfExtras::from),
            ));
        }

        let mesh = super::GltfMesh::new(
            &gltf_mesh,
            primitives,
            gltf_mesh.extras().as_deref().map(GltfExtras::from),
        );

        let handle = load_context.add_labeled_asset(mesh.asset_label().to_string(), mesh);
        if let Some(name) = gltf_mesh.name() {
            named_meshes.insert(name.into(), handle.clone());
        }
        meshes.push(handle);
    }

    let skinned_mesh_inverse_bindposes: Vec<_> = gltf
        .skins()
        .map(|gltf_skin| {
            let reader = gltf_skin.reader(|buffer| Some(&buffer_data[buffer.index()]));
            let local_to_bone_bind_matrices: Vec<Mat4> = reader
                .read_inverse_bind_matrices()
                .map(|mats| mats.map(|mat| Mat4::from_cols_array_2d(&mat)).collect())
                .unwrap_or_else(|| {
                    core::iter::repeat_n(Mat4::IDENTITY, gltf_skin.joints().len()).collect()
                });

            load_context.add_labeled_asset(
                GltfAssetLabel::InverseBindMatrices(gltf_skin.index()).to_string(),
                SkinnedMeshInverseBindposes::from(local_to_bone_bind_matrices),
            )
        })
        .collect();

    let mut nodes = HashMap::<usize, Handle<GltfNode>>::default();
    let mut named_nodes = <HashMap<_, _>>::default();
    let mut skins = <HashMap<_, _>>::default();
    let mut named_skins = <HashMap<_, _>>::default();

    // First, create the node handles.
    for node in gltf.nodes() {
        let label = GltfAssetLabel::Node(node.index());
        let label_handle = load_context.get_label_handle(label.to_string());
        nodes.insert(node.index(), label_handle);
    }

    // Then check for cycles.
    check_for_cycles(&gltf)?;

    // Now populate the nodes.
    for node in gltf.nodes() {
        let skin = node.skin().map(|skin| {
            skins
                .entry(skin.index())
                .or_insert_with(|| {
                    let joints: Vec<_> = skin
                        .joints()
                        .map(|joint| nodes.get(&joint.index()).unwrap().clone())
                        .collect();

                    if joints.len() > MAX_JOINTS {
                        warn!(
                            "The glTF skin {} has {} joints, but the maximum supported is {}",
                            skin.name()
                                .map(ToString::to_string)
                                .unwrap_or_else(|| skin.index().to_string()),
                            joints.len(),
                            MAX_JOINTS
                        );
                    }

                    let gltf_skin = GltfSkin::new(
                        &skin,
                        joints,
                        skinned_mesh_inverse_bindposes[skin.index()].clone(),
                        skin.extras().as_deref().map(GltfExtras::from),
                    );

                    let handle = load_context
                        .add_labeled_asset(gltf_skin.asset_label().to_string(), gltf_skin);

                    if let Some(name) = skin.name() {
                        named_skins.insert(name.into(), handle.clone());
                    }

                    handle
                })
                .clone()
        });

        let children = node
            .children()
            .map(|child| nodes.get(&child.index()).unwrap().clone())
            .collect();

        let mesh = node
            .mesh()
            .map(|mesh| mesh.index())
            .and_then(|i| meshes.get(i).cloned());

        let gltf_node = GltfNode::new(
            &node,
            children,
            mesh,
            node_transform(&node),
            skin,
            node.extras().as_deref().map(GltfExtras::from),
        );

        #[cfg(feature = "bevy_animation")]
        let gltf_node = gltf_node.with_animation_root(animation_roots.contains(&node.index()));

        let handle = load_context.add_labeled_asset(gltf_node.asset_label().to_string(), gltf_node);
        nodes.insert(node.index(), handle.clone());
        if let Some(name) = node.name() {
            named_nodes.insert(name.into(), handle);
        }
    }

    let mut nodes_to_sort = nodes.into_iter().collect::<Vec<_>>();
    nodes_to_sort.sort_by_key(|(i, _)| *i);
    let nodes = nodes_to_sort
        .into_iter()
        .map(|(_, resolved)| resolved)
        .collect();

    let mut scenes = vec![];
    let mut named_scenes = <HashMap<_, _>>::default();
    let mut active_camera_found = false;
    for scene in gltf.scenes() {
        let mut err = None;
        let mut world = World::default();
        let mut node_index_to_entity_map = <HashMap<_, _>>::default();
        let mut entity_to_skin_index_map = EntityHashMap::default();
        let mut scene_load_context = load_context.begin_labeled_asset();

        let world_root_id = world
            .spawn((Transform::default(), Visibility::default()))
            .with_children(|parent| {
                for node in scene.nodes() {
                    let result = load_node(
                        &node,
                        parent,
                        load_context,
                        &mut scene_load_context,
                        settings,
                        &mut node_index_to_entity_map,
                        &mut entity_to_skin_index_map,
                        &mut active_camera_found,
                        &Transform::default(),
                        #[cfg(feature = "bevy_animation")]
                        &animation_roots,
                        #[cfg(feature = "bevy_animation")]
                        None,
                        &gltf.document,
                        uris,
                    );
                    if result.is_err() {
                        err = Some(result);
                        return;
                    }
                }
            })
            .id();

        if let Some(extras) = scene.extras().as_ref() {
            world.entity_mut(world_root_id).insert(GltfSceneExtras {
                value: extras.get().to_string(),
            });
        }

        if let Some(Err(err)) = err {
            return Err(err);
        }

        #[cfg(feature = "bevy_animation")]
        {
            // for each node root in a scene, check if it's the root of an animation
            // if it is, add the AnimationPlayer component
            for node in scene.nodes() {
                if animation_roots.contains(&node.index()) {
                    world
                        .entity_mut(*node_index_to_entity_map.get(&node.index()).unwrap())
                        .insert(AnimationPlayer::default());
                }
            }
        }

        for (&entity, &skin_index) in &entity_to_skin_index_map {
            let mut entity = world.entity_mut(entity);
            let skin = gltf.skins().nth(skin_index).unwrap();
            let joint_entities: Vec<_> = skin
                .joints()
                .map(|node| node_index_to_entity_map[&node.index()])
                .collect();

            entity.insert(SkinnedMesh {
                inverse_bindposes: skinned_mesh_inverse_bindposes[skin_index].clone(),
                joints: joint_entities,
            });
        }
        let loaded_scene = scene_load_context.finish(Scene::new(world));
        let scene_handle = load_context.add_loaded_labeled_asset(
            GltfAssetLabel::Scene(scene.index()).to_string(),
            loaded_scene,
        );

        if let Some(name) = scene.name() {
            named_scenes.insert(name.into(), scene_handle.clone());
        }
        scenes.push(scene_handle);
    }

    Ok(Gltf {
        default_scene: gltf
            .default_scene()
            .and_then(|scene| scenes.get(scene.index()))
            .cloned(),
        scenes,
        named_scenes,
        meshes,
        named_meshes,
        skins: skins.into_values().collect(),
        named_skins,
        materials,
        named_materials,
        nodes,
        named_nodes,
        #[cfg(feature = "bevy_animation")]
        animations,
        #[cfg(feature = "bevy_animation")]
        named_animations,
        source: if settings.include_source {
            Some(gltf)
        } else {
            None
        },
    })
}

/// The texture extensions whose `source` names an image this loader decodes, in the order one is
/// picked when a texture carries several: `KHR_texture_basisu` (KTX2, through the host's
/// transcoder), `EXT_texture_webp` and `MSFT_texture_dds`. They are the extensions a file may
/// require with no `source` on its textures: `gltf`'s `allow_empty_texture` feature allows the
/// basisu and dds ones, and `parse_gltf` the webp one.
const SOURCE_EXTENSIONS: [&str; 3] = ["KHR_texture_basisu", "EXT_texture_webp", "MSFT_texture_dds"];

/// The image index a texture's [`SOURCE_EXTENSIONS`] entry names, when the texture has no
/// `source` of its own and the index is in range. A texture with a PNG/JPEG fallback keeps it:
/// the fallback always decodes, while its KTX2 may be a codec the host can't transcode (ETC1S).
fn extension_source(texture: &gltf::json::Texture, image_count: usize) -> Option<u32> {
    // `allow_empty_texture` stores a missing `source` as u32::MAX
    if texture.source.value() != u32::MAX as usize {
        return None;
    }
    let extensions = &texture.extensions.as_ref()?.others;
    let source = SOURCE_EXTENSIONS
        .iter()
        .find_map(|name| extensions.get(*name)?.get("source")?.as_u64())?;
    (source < image_count as u64).then_some(source as u32)
}

/// Points every texture whose only image is an extension's ([`SOURCE_EXTENSIONS`]) at that
/// image, so the rest of the loader reads it as the texture's ordinary `source`: by path through
/// the asset server, or embedded through `Image::from_buffer_at` at its labelled path. A KTX2
/// ends in `bevy_image`'s KTX2 decode, where the host's transcoder
/// (`bevy_image::set_ktx2_transcoder`) takes UASTC; a WebP or DDS in bevy's own decoders.
/// `gltf`'s `allow_empty_texture` feature and `parse_gltf` are what let a file that requires one
/// of these, and whose textures have no `source`, through validation.
fn prefer_extension_sources(gltf: gltf::Gltf) -> gltf::Gltf {
    let image_count = gltf.document.images().len();
    if !gltf
        .document
        .as_json()
        .textures
        .iter()
        .any(|texture| extension_source(texture, image_count).is_some())
    {
        return gltf;
    }
    let gltf::Gltf { document, blob } = gltf;
    let mut root = document.into_json();
    for texture in &mut root.textures {
        if let Some(source) = extension_source(texture, image_count) {
            texture.source = gltf::json::Index::new(source);
        }
    }
    gltf::Gltf {
        // only in-range image indices were written, over a document that already validated
        document: Document::from_json_without_validation(root),
        blob,
    }
}

/// Loads a glTF texture as a bevy [`Image`] and returns it together with its label. An image
/// embedded in the file (buffer view or `data:` URI) is decoded at its labelled path
/// (`model.glb#Texture0`), so a KTX2 among them reaches the host's transcoder as glTF content:
/// one it can't transcode fails to load rather than fall to bevy's own KTX2 decode.
#[expect(clippy::too_many_arguments, reason = "the glTF's path joins the texture's context")]
fn load_image<'a, 'b>(
    gltf_texture: gltf::Texture<'a>,
    buffer_data: &[Vec<u8>],
    linear_textures: &HashSet<usize>,
    gltf_path: &AssetPath<'_>,
    parent_path: &'b Path,
    uris: GltfUris<'_>,
    supported_compressed_formats: CompressedImageFormats,
    render_asset_usages: RenderAssetUsages,
    transfer_priority: RenderAssetTransferPriority,
) -> Result<ImageOrPath, GltfError> {
    let is_srgb = !linear_textures.contains(&gltf_texture.index());
    let sampler_descriptor = texture_sampler(&gltf_texture);

    // `render_asset_usages` is the caller's `load_materials`. Empty means the materials
    // these textures feed are retained in neither world, so nothing can ever sample them:
    // decode is pure cost (CPU on load, and the pixels stay resident for the life of the
    // asset). Register a 1x1 placeholder under the normal texture label instead, so
    // material texture handles and the asset dependency graph still resolve — skipping
    // the label entirely would leave `texture_handle`'s labelled handles dangling.
    //
    // Applies to the two sources decoded inline here (buffer views and `data:` URIs).
    // Textures referencing an external file are left alone: `texture_handle` resolves
    // those to a path handle rather than the label, so a placeholder under the label
    // would be ignored while the real file loaded anyway.
    //
    // A texture with no image at all (`allow_empty_texture`: its only image is in an extension
    // `prefer_extension_sources` doesn't read) gets the same placeholder, which `texture_handle`
    // points it at.
    let source = gltf_texture.source().filter(|image| {
        !(render_asset_usages.is_empty()
            && match image.source() {
                Source::View { .. } => true,
                Source::Uri { uri, .. } => DataUri::parse(uri).is_ok(),
            })
    });
    let Some(source) = source else {
        let mut image = Image::new_fill(
            bevy_render::render_resource::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
            bevy_render::render_resource::TextureDimension::D2,
            &[255, 255, 255, 255],
            if is_srgb {
                bevy_render::render_resource::TextureFormat::Rgba8UnormSrgb
            } else {
                bevy_render::render_resource::TextureFormat::Rgba8Unorm
            },
            render_asset_usages,
        );
        image.sampler = ImageSampler::Descriptor(sampler_descriptor);
        image.transfer_priority = transfer_priority;
        return Ok(ImageOrPath::Image {
            image,
            label: GltfAssetLabel::Texture(gltf_texture.index()),
        });
    };

    #[cfg(all(debug_assertions, feature = "dds"))]
    let name = gltf_texture
        .name()
        .map_or("Unknown GLTF Texture".to_string(), ToString::to_string);
    let texture_path = gltf_path
        .clone_owned()
        .with_label(GltfAssetLabel::Texture(gltf_texture.index()).to_string());
    match source.source() {
        Source::View { view, mime_type } => {
            let start = view.offset();
            let end = view.offset() + view.length();
            let buffer = &buffer_data[view.buffer().index()][start..end];
            let image = Image::from_buffer_at(
                #[cfg(all(debug_assertions, feature = "dds"))]
                name,
                buffer,
                ImageType::MimeType(mime_type),
                supported_compressed_formats,
                is_srgb,
                ImageSampler::Descriptor(sampler_descriptor),
                render_asset_usages,
                Some(&texture_path),
            )?;

            // wasm can't sample Rgba16Unorm; native keeps 16-bit except for sRGB
            // (colour) textures, which have no 16-bit sRGB format and would
            // otherwise render too bright in a linear format.
            let convert_16bit = image.texture_descriptor.format
                == bevy_render::render_resource::TextureFormat::Rgba16Unorm
                && (cfg!(target_arch = "wasm32") || is_srgb);
            let image = if convert_16bit {
                // preserve sampler/view-descriptor and honor sRGB — Image::new
                // otherwise resets them, dropping the glTF wrap mode and leaving
                // sRGB data in a linear format (washed-out colors) on wasm.
                let sampler = image.sampler.clone();
                let texture_view_descriptor = image.texture_view_descriptor.clone();
                let data = image
                    .data
                    .unwrap()
                    .chunks_exact(2)
                    .map(|pair| {
                        (u16::from_le_bytes([pair[0], pair[1]]) as f32 / u16::MAX as f32
                            * u8::MAX as f32) as u8
                    })
                    .collect::<Vec<_>>();
                let format = if is_srgb {
                    bevy_render::render_resource::TextureFormat::Rgba8UnormSrgb
                } else {
                    bevy_render::render_resource::TextureFormat::Rgba8Unorm
                };
                let mut image = Image::new(
                    image.texture_descriptor.size,
                    image.texture_descriptor.dimension,
                    data,
                    format,
                    image.asset_usage,
                );
                image.sampler = sampler;
                image.texture_view_descriptor = texture_view_descriptor;
                image
            } else {
                image
            };

            #[cfg(feature = "reduce_image_sizes")]
            let image = if image.data.as_ref().unwrap().len() > 1024 * 1024 * 4 {
                use bevy_image::TextureFormatPixelInfo;

                let is_srgb = image.texture_descriptor.format.is_srgb();
                let asset_usage = image.asset_usage;
                let pixel_size = image.texture_descriptor.format.pixel_size() as u32;

                let empty_image = Image {
                    data: None,
                    texture_descriptor: image.texture_descriptor.clone(),
                    sampler: image.sampler.clone(),
                    texture_view_descriptor: image.texture_view_descriptor.clone(),
                    asset_usage: image.asset_usage,
                    transfer_priority: image.transfer_priority,
                };

                match image.try_into_dynamic() {
                    Ok(dyn_image) => {
                        let dyn_image = dyn_image.resize(
                            1024 * 4 / pixel_size,
                            1024 * 4 / pixel_size,
                            image::imageops::FilterType::CatmullRom,
                        );
                        let resized_image = Image::from_dynamic(dyn_image, is_srgb, asset_usage);
                        let mut texture_descriptor = resized_image.texture_descriptor;
                        texture_descriptor.usage = empty_image.texture_descriptor.usage;
                        texture_descriptor.view_formats =
                            empty_image.texture_descriptor.view_formats;
                        Image {
                            data: resized_image.data,
                            texture_descriptor,
                            ..empty_image
                        }
                    }
                    Err(e) => {
                        let image = e.image();
                        warn!("failed to resize {:?}", image.texture_descriptor.format);
                        image
                    }
                }
            } else {
                image
            };

            let image = Image {
                transfer_priority,
                ..image
            };

            Ok(ImageOrPath::Image {
                image,
                label: GltfAssetLabel::Texture(gltf_texture.index()),
            })
        }
        Source::Uri { uri, mime_type } => {
            let uri = percent_encoding::percent_decode_str(uri)
                .decode_utf8()
                .unwrap();
            let uri = uri.as_ref();
            if let Ok(data_uri) = DataUri::parse(uri) {
                let bytes = data_uri.decode()?;
                let image_type = ImageType::MimeType(data_uri.mime_type);

                let image = Image::from_buffer_at(
                    #[cfg(all(debug_assertions, feature = "dds"))]
                    name,
                    &bytes,
                    mime_type.map(ImageType::MimeType).unwrap_or(image_type),
                    supported_compressed_formats,
                    is_srgb,
                    ImageSampler::Descriptor(sampler_descriptor),
                    render_asset_usages,
                    Some(&texture_path),
                )?;

                // wasm can't sample Rgba16Unorm; native keeps 16-bit except for
                // sRGB (colour) textures, which have no 16-bit sRGB format and
                // would otherwise render too bright in a linear format.
                let convert_16bit = image.texture_descriptor.format
                    == bevy_render::render_resource::TextureFormat::Rgba16Unorm
                    && (cfg!(target_arch = "wasm32") || is_srgb);
                let image = if convert_16bit {
                    // preserve sampler/view-descriptor that Image::new would reset
                    // (else the glTF wrap mode is lost on 16-bit textures on wasm)
                    let sampler = image.sampler.clone();
                    let texture_view_descriptor = image.texture_view_descriptor.clone();
                    let data = image
                        .data
                        .unwrap()
                        .chunks_exact(2)
                        .map(|pair| {
                            (u16::from_le_bytes([pair[0], pair[1]]) as f32 / u16::MAX as f32
                                * u8::MAX as f32) as u8
                        })
                        .collect::<Vec<_>>();
                    // sRGB textures need an *Srgb format so the GPU decodes on
                    // sample; hardcoding Unorm leaves sRGB data linear (washed out).
                    let format = if is_srgb {
                        bevy_render::render_resource::TextureFormat::Rgba8UnormSrgb
                    } else {
                        bevy_render::render_resource::TextureFormat::Rgba8Unorm
                    };
                    let mut image = Image::new(
                        image.texture_descriptor.size,
                        image.texture_descriptor.dimension,
                        data,
                        format,
                        image.asset_usage,
                    );
                    image.sampler = sampler;
                    image.texture_view_descriptor = texture_view_descriptor;
                    image
                } else {
                    image
                };

                #[cfg(feature = "reduce_image_sizes")]
                let image = if image.data.as_ref().unwrap().len() > 1024 * 1024 * 4 {
                    use bevy_image::TextureFormatPixelInfo;

                    let is_srgb = image.texture_descriptor.format.is_srgb();
                    let asset_usage = image.asset_usage;
                    let pixel_size = image.texture_descriptor.format.pixel_size() as u32;

                    let empty_image = Image {
                        data: None,
                        texture_descriptor: image.texture_descriptor.clone(),
                        sampler: image.sampler.clone(),
                        texture_view_descriptor: image.texture_view_descriptor.clone(),
                        asset_usage: image.asset_usage,
                        transfer_priority: image.transfer_priority,
                    };

                    match image.try_into_dynamic() {
                        Ok(dyn_image) => {
                            let dyn_image = dyn_image.resize(
                                1024 * 4 / pixel_size,
                                1024 * 4 / pixel_size,
                                image::imageops::FilterType::CatmullRom,
                            );
                            let resized_image =
                                Image::from_dynamic(dyn_image, is_srgb, asset_usage);
                            let mut texture_descriptor = resized_image.texture_descriptor;
                            texture_descriptor.usage = empty_image.texture_descriptor.usage;
                            texture_descriptor.view_formats =
                                empty_image.texture_descriptor.view_formats;
                            Image {
                                data: resized_image.data,
                                texture_descriptor,
                                ..empty_image
                            }
                        }
                        Err(e) => {
                            let image = e.image();
                            warn!("failed to resize {:?}", image.texture_descriptor.format);
                            image
                        }
                    }
                } else {
                    image
                };

                let image = Image {
                    transfer_priority,
                    ..image
                };

                Ok(ImageOrPath::Image {
                    image,
                    label: GltfAssetLabel::Texture(gltf_texture.index()),
                })
            } else {
                let image_path = uris.image(&gltf_texture, parent_path, uri);
                Ok(ImageOrPath::Path {
                    path: image_path,
                    is_srgb,
                    sampler_descriptor,
                    render_asset_usages,
                })
            }
        }
    }
}

/// Loads a glTF material as a bevy [`StandardMaterial`] and returns it.
fn load_material(
    material: &Material,
    load_context: &mut LoadContext,
    document: &Document,
    is_scale_inverted: bool,
    uris: GltfUris<'_>,
) -> Handle<StandardMaterial> {
    let material_label = material_label(material, is_scale_inverted);
    load_context.labeled_asset_scope(material_label.to_string(), |load_context| {
        let pbr = material.pbr_metallic_roughness();

        // TODO: handle missing label handle errors here?
        let color = pbr.base_color_factor();
        let base_color_channel = pbr
            .base_color_texture()
            .map(|info| uv_channel(material, "base color", info.tex_coord()))
            .unwrap_or_default();
        let base_color_texture = pbr
            .base_color_texture()
            .map(|info| texture_handle(&info.texture(), load_context, uris));

        let uv_transform = pbr
            .base_color_texture()
            .and_then(|info| info.texture_transform().map(texture_transform_to_affine2))
            .unwrap_or_default();

        let normal_map_channel = material
            .normal_texture()
            .map(|info| uv_channel(material, "normal map", info.tex_coord()))
            .unwrap_or_default();
        let normal_map_texture: Option<Handle<Image>> =
            material.normal_texture().map(|normal_texture| {
                // TODO: handle normal_texture.scale
                texture_handle(&normal_texture.texture(), load_context, uris)
            });

        let metallic_roughness_channel = pbr
            .metallic_roughness_texture()
            .map(|info| uv_channel(material, "metallic/roughness", info.tex_coord()))
            .unwrap_or_default();
        let metallic_roughness_texture = pbr.metallic_roughness_texture().map(|info| {
            warn_on_differing_texture_transforms(
                material,
                &info,
                uv_transform,
                "metallic/roughness",
            );
            texture_handle(&info.texture(), load_context, uris)
        });

        let occlusion_channel = material
            .occlusion_texture()
            .map(|info| uv_channel(material, "occlusion", info.tex_coord()))
            .unwrap_or_default();
        let occlusion_texture = material.occlusion_texture().map(|occlusion_texture| {
            // TODO: handle occlusion_texture.strength() (a scalar multiplier for occlusion strength)
            texture_handle(&occlusion_texture.texture(), load_context, uris)
        });

        let emissive = material.emissive_factor();
        let emissive_channel = material
            .emissive_texture()
            .map(|info| uv_channel(material, "emissive", info.tex_coord()))
            .unwrap_or_default();
        let emissive_texture = material.emissive_texture().map(|info| {
            // TODO: handle occlusion_texture.strength() (a scalar multiplier for occlusion strength)
            warn_on_differing_texture_transforms(material, &info, uv_transform, "emissive");
            texture_handle(&info.texture(), load_context, uris)
        });

        #[cfg(feature = "pbr_transmission_textures")]
        let (specular_transmission, specular_transmission_channel, specular_transmission_texture) =
            material
                .transmission()
                .map_or((0.0, UvChannel::Uv0, None), |transmission| {
                    let specular_transmission_channel = transmission
                        .transmission_texture()
                        .map(|info| uv_channel(material, "specular/transmission", info.tex_coord()))
                        .unwrap_or_default();
                    let transmission_texture: Option<Handle<Image>> = transmission
                        .transmission_texture()
                        .map(|transmission_texture| {
                            texture_handle(
                                &transmission_texture.texture(),
                                load_context,
                                uris,
                            )
                        });

                    (
                        transmission.transmission_factor(),
                        specular_transmission_channel,
                        transmission_texture,
                    )
                });

        #[cfg(not(feature = "pbr_transmission_textures"))]
        let specular_transmission = material
            .transmission()
            .map_or(0.0, |transmission| transmission.transmission_factor());

        #[cfg(feature = "pbr_transmission_textures")]
        let (
            thickness,
            thickness_channel,
            thickness_texture,
            attenuation_distance,
            attenuation_color,
        ) = material.volume().map_or(
            (0.0, UvChannel::Uv0, None, f32::INFINITY, [1.0, 1.0, 1.0]),
            |volume| {
                let thickness_channel = volume
                    .thickness_texture()
                    .map(|info| uv_channel(material, "thickness", info.tex_coord()))
                    .unwrap_or_default();
                let thickness_texture: Option<Handle<Image>> =
                    volume.thickness_texture().map(|thickness_texture| {
                        texture_handle(&thickness_texture.texture(), load_context, uris)
                    });

                (
                    volume.thickness_factor(),
                    thickness_channel,
                    thickness_texture,
                    volume.attenuation_distance(),
                    volume.attenuation_color(),
                )
            },
        );

        #[cfg(not(feature = "pbr_transmission_textures"))]
        let (thickness, attenuation_distance, attenuation_color) =
            material
                .volume()
                .map_or((0.0, f32::INFINITY, [1.0, 1.0, 1.0]), |volume| {
                    (
                        volume.thickness_factor(),
                        volume.attenuation_distance(),
                        volume.attenuation_color(),
                    )
                });

        let ior = material.ior().unwrap_or(1.5);

        // Parse the `KHR_materials_clearcoat` extension data if necessary.
        let clearcoat = ClearcoatExtension::parse(load_context, document, material, uris)
            .unwrap_or_default();

        // Parse the `KHR_materials_anisotropy` extension data if necessary.
        let anisotropy = AnisotropyExtension::parse(load_context, document, material, uris)
            .unwrap_or_default();

        // Parse the `KHR_materials_specular` extension data if necessary.
        let specular = SpecularExtension::parse(load_context, document, material, uris)
            .unwrap_or_default();

        // We need to operate in the Linear color space and be willing to exceed 1.0 in our channels
        let base_emissive = LinearRgba::rgb(emissive[0], emissive[1], emissive[2]);
        let emissive = base_emissive * material.emissive_strength().unwrap_or(1.0);

        StandardMaterial {
            base_color: Color::linear_rgba(color[0], color[1], color[2], color[3]),
            base_color_channel,
            base_color_texture,
            perceptual_roughness: pbr.roughness_factor(),
            metallic: pbr.metallic_factor(),
            metallic_roughness_channel,
            metallic_roughness_texture,
            normal_map_channel,
            normal_map_texture,
            double_sided: material.double_sided(),
            cull_mode: if material.double_sided() {
                None
            } else if is_scale_inverted {
                Some(Face::Front)
            } else {
                Some(Face::Back)
            },
            occlusion_channel,
            occlusion_texture,
            emissive,
            emissive_channel,
            emissive_texture,
            specular_transmission,
            #[cfg(feature = "pbr_transmission_textures")]
            specular_transmission_channel,
            #[cfg(feature = "pbr_transmission_textures")]
            specular_transmission_texture,
            thickness,
            #[cfg(feature = "pbr_transmission_textures")]
            thickness_channel,
            #[cfg(feature = "pbr_transmission_textures")]
            thickness_texture,
            ior,
            attenuation_distance,
            attenuation_color: Color::linear_rgb(
                attenuation_color[0],
                attenuation_color[1],
                attenuation_color[2],
            ),
            unlit: material.unlit(),
            alpha_mode: alpha_mode(material),
            uv_transform,
            clearcoat: clearcoat.clearcoat_factor.unwrap_or_default() as f32,
            clearcoat_perceptual_roughness: clearcoat.clearcoat_roughness_factor.unwrap_or_default()
                as f32,
            #[cfg(feature = "pbr_multi_layer_material_textures")]
            clearcoat_channel: clearcoat.clearcoat_channel,
            #[cfg(feature = "pbr_multi_layer_material_textures")]
            clearcoat_texture: clearcoat.clearcoat_texture,
            #[cfg(feature = "pbr_multi_layer_material_textures")]
            clearcoat_roughness_channel: clearcoat.clearcoat_roughness_channel,
            #[cfg(feature = "pbr_multi_layer_material_textures")]
            clearcoat_roughness_texture: clearcoat.clearcoat_roughness_texture,
            #[cfg(feature = "pbr_multi_layer_material_textures")]
            clearcoat_normal_channel: clearcoat.clearcoat_normal_channel,
            #[cfg(feature = "pbr_multi_layer_material_textures")]
            clearcoat_normal_texture: clearcoat.clearcoat_normal_texture,
            anisotropy_strength: anisotropy.anisotropy_strength.unwrap_or_default() as f32,
            anisotropy_rotation: anisotropy.anisotropy_rotation.unwrap_or_default() as f32,
            #[cfg(feature = "pbr_anisotropy_texture")]
            anisotropy_channel: anisotropy.anisotropy_channel,
            #[cfg(feature = "pbr_anisotropy_texture")]
            anisotropy_texture: anisotropy.anisotropy_texture,
            // From the `KHR_materials_specular` spec:
            // <https://github.com/KhronosGroup/glTF/tree/main/extensions/2.0/Khronos/KHR_materials_specular#materials-with-reflectance-parameter>
            reflectance: specular.specular_factor.unwrap_or(1.0) as f32 * 0.5,
            #[cfg(feature = "pbr_specular_textures")]
            specular_channel: specular.specular_channel,
            #[cfg(feature = "pbr_specular_textures")]
            specular_texture: specular.specular_texture,
            specular_tint: match specular.specular_color_factor {
                Some(color) => Color::linear_rgb(color[0] as f32, color[1] as f32, color[2] as f32),
                None => Color::WHITE,
            },
            #[cfg(feature = "pbr_specular_textures")]
            specular_tint_channel: specular.specular_color_channel,
            #[cfg(feature = "pbr_specular_textures")]
            specular_tint_texture: specular.specular_color_texture,
            ..Default::default()
        }
    })
}

/// Loads a glTF node.
#[cfg_attr(
    not(target_arch = "wasm32"),
    expect(
        clippy::result_large_err,
        reason = "`GltfError` is only barely past the threshold for large errors."
    )
)]
fn load_node(
    gltf_node: &Node,
    child_spawner: &mut ChildSpawner,
    root_load_context: &LoadContext,
    load_context: &mut LoadContext,
    settings: &GltfLoaderSettings,
    node_index_to_entity_map: &mut HashMap<usize, Entity>,
    entity_to_skin_index_map: &mut EntityHashMap<usize>,
    active_camera_found: &mut bool,
    parent_transform: &Transform,
    #[cfg(feature = "bevy_animation")] animation_roots: &HashSet<usize>,
    #[cfg(feature = "bevy_animation")] mut animation_context: Option<AnimationContext>,
    document: &Document,
    uris: GltfUris<'_>,
) -> Result<(), GltfError> {
    let mut gltf_error = None;
    let transform = node_transform(gltf_node);
    let world_transform = *parent_transform * transform;
    // according to https://registry.khronos.org/glTF/specs/2.0/glTF-2.0.html#instantiation,
    // if the determinant of the transform is negative we must invert the winding order of
    // triangles in meshes on the node.
    // instead we equivalently test if the global scale is inverted by checking if the number
    // of negative scale factors is odd. if so we will assign a copy of the material with face
    // culling inverted, rather than modifying the mesh data directly.
    let is_scale_inverted = world_transform.scale.is_negative_bitmask().count_ones() & 1 == 1;
    let mut node = child_spawner.spawn((transform, Visibility::default()));

    let name = node_name(gltf_node);
    node.insert(name.clone());

    #[cfg(feature = "bevy_animation")]
    if animation_context.is_none() && animation_roots.contains(&gltf_node.index()) {
        // This is an animation root. Make a new animation context.
        animation_context = Some(AnimationContext {
            root: node.id(),
            path: SmallVec::new(),
        });
    }

    #[cfg(feature = "bevy_animation")]
    if let Some(ref mut animation_context) = animation_context {
        animation_context.path.push(name);

        node.insert(AnimationTarget {
            id: AnimationTargetId::from_names(animation_context.path.iter()),
            player: animation_context.root,
        });
    }

    if let Some(extras) = gltf_node.extras() {
        node.insert(GltfExtras {
            value: extras.get().to_string(),
        });
    }

    // create camera node
    if settings.load_cameras {
        if let Some(camera) = gltf_node.camera() {
            let projection = match camera.projection() {
                gltf::camera::Projection::Orthographic(orthographic) => {
                    let xmag = orthographic.xmag();
                    let orthographic_projection = OrthographicProjection {
                        near: orthographic.znear(),
                        far: orthographic.zfar(),
                        scaling_mode: ScalingMode::FixedHorizontal {
                            viewport_width: xmag,
                        },
                        ..OrthographicProjection::default_3d()
                    };

                    Projection::Orthographic(orthographic_projection)
                }
                gltf::camera::Projection::Perspective(perspective) => {
                    let mut perspective_projection: PerspectiveProjection = PerspectiveProjection {
                        fov: perspective.yfov(),
                        near: perspective.znear(),
                        ..Default::default()
                    };
                    if let Some(zfar) = perspective.zfar() {
                        perspective_projection.far = zfar;
                    }
                    if let Some(aspect_ratio) = perspective.aspect_ratio() {
                        perspective_projection.aspect_ratio = aspect_ratio;
                    }
                    Projection::Perspective(perspective_projection)
                }
            };
            node.insert((
                Camera3d::default(),
                projection,
                transform,
                Camera {
                    is_active: !*active_camera_found,
                    ..Default::default()
                },
            ));

            *active_camera_found = true;
        }
    }

    // Map node index to entity
    node_index_to_entity_map.insert(gltf_node.index(), node.id());

    let mut morph_weights = None;

    node.with_children(|parent| {
        // Only include meshes in the output if they're set to be retained in the MAIN_WORLD and/or RENDER_WORLD by the load_meshes flag
        if !settings.load_meshes.is_empty() {
            if let Some(mesh) = gltf_node.mesh() {
                // append primitives
                for primitive in mesh.primitives() {
                    let material = primitive.material();
                    let material_label = material_label(&material, is_scale_inverted).to_string();

                    // This will make sure we load the default material now since it would not have been
                    // added when iterating over all the gltf materials (since the default material is
                    // not explicitly listed in the gltf).
                    // It also ensures an inverted scale copy is instantiated if required.
                    if !root_load_context.has_labeled_asset(&material_label)
                        && !load_context.has_labeled_asset(&material_label)
                    {
                        load_material(
                            &material,
                            load_context,
                            document,
                            is_scale_inverted,
                            uris,
                        );
                    }

                    let primitive_label = GltfAssetLabel::Primitive {
                        mesh: mesh.index(),
                        primitive: primitive.index(),
                    };
                    let (bounds_min, bounds_max) = position_bounds(&primitive);

                    let mut mesh_entity = parent.spawn((
                        // TODO: handle missing label handle errors here?
                        Mesh3d(load_context.get_label_handle(primitive_label.to_string())),
                        MeshMaterial3d::<StandardMaterial>(
                            load_context.get_label_handle(&material_label),
                        ),
                    ));

                    let target_count = primitive.morph_targets().len();
                    if target_count != 0 {
                        let weights = match mesh.weights() {
                            Some(weights) => weights.to_vec(),
                            None => vec![0.0; target_count],
                        };

                        if morph_weights.is_none() {
                            morph_weights = Some(weights.clone());
                        }

                        // unwrap: the parent's call to `MeshMorphWeights::new`
                        // means this code doesn't run if it returns an `Err`.
                        // According to https://registry.khronos.org/glTF/specs/2.0/glTF-2.0.html#morph-targets
                        // they should all have the same length.
                        // > All morph target accessors MUST have the same count as
                        // > the accessors of the original primitive.
                        mesh_entity.insert(MeshMorphWeights::new(weights).unwrap());
                    }
                    mesh_entity.insert(Aabb::from_min_max(bounds_min, bounds_max));

                    if let Some(extras) = primitive.extras() {
                        mesh_entity.insert(GltfExtras {
                            value: extras.get().to_string(),
                        });
                    }

                    if let Some(extras) = mesh.extras() {
                        mesh_entity.insert(GltfMeshExtras {
                            value: extras.get().to_string(),
                        });
                    }

                    if let Some(extras) = material.extras() {
                        mesh_entity.insert(GltfMaterialExtras {
                            value: extras.get().to_string(),
                        });
                    }

                    if let Some(name) = material.name() {
                        mesh_entity.insert(GltfMaterialName(String::from(name)));
                    }

                    mesh_entity.insert(Name::new(primitive_name(&mesh, &primitive)));
                    // Mark for adding skinned mesh
                    if let Some(skin) = gltf_node.skin() {
                        entity_to_skin_index_map.insert(mesh_entity.id(), skin.index());
                    }
                }
            }
        }

        if settings.load_lights {
            if let Some(light) = gltf_node.light() {
                match light.kind() {
                    gltf::khr_lights_punctual::Kind::Directional => {
                        let mut entity = parent.spawn(DirectionalLight {
                            color: Color::srgb_from_array(light.color()),
                            // NOTE: KHR_punctual_lights defines the intensity units for directional
                            // lights in lux (lm/m^2) which is what we need.
                            illuminance: light.intensity(),
                            ..Default::default()
                        });
                        if let Some(name) = light.name() {
                            entity.insert(Name::new(name.to_string()));
                        }
                        if let Some(extras) = light.extras() {
                            entity.insert(GltfExtras {
                                value: extras.get().to_string(),
                            });
                        }
                    }
                    gltf::khr_lights_punctual::Kind::Point => {
                        let mut entity = parent.spawn(PointLight {
                            color: Color::srgb_from_array(light.color()),
                            // NOTE: KHR_punctual_lights defines the intensity units for point lights in
                            // candela (lm/sr) which is luminous intensity and we need luminous power.
                            // For a point light, luminous power = 4 * pi * luminous intensity
                            intensity: light.intensity() * core::f32::consts::PI * 4.0,
                            range: light.range().unwrap_or(20.0),
                            radius: 0.0,
                            ..Default::default()
                        });
                        if let Some(name) = light.name() {
                            entity.insert(Name::new(name.to_string()));
                        }
                        if let Some(extras) = light.extras() {
                            entity.insert(GltfExtras {
                                value: extras.get().to_string(),
                            });
                        }
                    }
                    gltf::khr_lights_punctual::Kind::Spot {
                        inner_cone_angle,
                        outer_cone_angle,
                    } => {
                        let mut entity = parent.spawn(SpotLight {
                            color: Color::srgb_from_array(light.color()),
                            // NOTE: KHR_punctual_lights defines the intensity units for spot lights in
                            // candela (lm/sr) which is luminous intensity and we need luminous power.
                            // For a spot light, we map luminous power = 4 * pi * luminous intensity
                            intensity: light.intensity() * core::f32::consts::PI * 4.0,
                            range: light.range().unwrap_or(20.0),
                            radius: light.range().unwrap_or(0.0),
                            inner_angle: inner_cone_angle,
                            outer_angle: outer_cone_angle,
                            ..Default::default()
                        });
                        if let Some(name) = light.name() {
                            entity.insert(Name::new(name.to_string()));
                        }
                        if let Some(extras) = light.extras() {
                            entity.insert(GltfExtras {
                                value: extras.get().to_string(),
                            });
                        }
                    }
                }
            }
        }

        // append other nodes
        for child in gltf_node.children() {
            if let Err(err) = load_node(
                &child,
                parent,
                root_load_context,
                load_context,
                settings,
                node_index_to_entity_map,
                entity_to_skin_index_map,
                active_camera_found,
                &world_transform,
                #[cfg(feature = "bevy_animation")]
                animation_roots,
                #[cfg(feature = "bevy_animation")]
                animation_context.clone(),
                document,
                uris,
            ) {
                gltf_error = Some(err);
                return;
            }
        }
    });

    // Only include meshes in the output if they're set to be retained in the MAIN_WORLD and/or RENDER_WORLD by the load_meshes flag
    if !settings.load_meshes.is_empty() {
        if let (Some(mesh), Some(weights)) = (gltf_node.mesh(), morph_weights) {
            let primitive_label = mesh.primitives().next().map(|p| GltfAssetLabel::Primitive {
                mesh: mesh.index(),
                primitive: p.index(),
            });
            let first_mesh =
                primitive_label.map(|label| load_context.get_label_handle(label.to_string()));
            node.insert(MorphWeights::new(weights, first_mesh)?);
        }
    }

    if let Some(err) = gltf_error {
        Err(err)
    } else {
        Ok(())
    }
}

/// Loads the raw glTF buffer data for a specific glTF file.
async fn load_buffers(
    gltf: &gltf::Gltf,
    load_context: &mut LoadContext<'_>,
    uri_resolver: Option<&GltfUriResolver>,
) -> Result<Vec<Vec<u8>>, GltfError> {
    const VALID_MIME_TYPES: &[&str] = &["application/octet-stream", "application/gltf-buffer"];

    let mut buffer_data = Vec::new();
    for buffer in gltf.buffers() {
        match buffer.source() {
            gltf::buffer::Source::Uri(uri) => {
                let uri = percent_encoding::percent_decode_str(uri)
                    .decode_utf8()
                    .unwrap();
                let uri = uri.as_ref();
                let buffer_bytes = match DataUri::parse(uri) {
                    Ok(data_uri) if VALID_MIME_TYPES.contains(&data_uri.mime_type) => {
                        data_uri.decode()?
                    }
                    Ok(_) => return Err(GltfError::BufferFormatUnsupported),
                    Err(()) => {
                        // TODO: Remove this and add dep
                        let parent_path = load_context.path().parent().unwrap();
                        let buffer_path = resolve_uri(uri_resolver, parent_path, uri);
                        load_context.read_asset_bytes(buffer_path).await?
                    }
                };
                buffer_data.push(buffer_bytes);
            }
            gltf::buffer::Source::Bin => {
                if let Some(blob) = gltf.blob.as_deref() {
                    buffer_data.push(blob.into());
                } else {
                    return Err(GltfError::MissingBlob);
                }
            }
        }
    }

    Ok(buffer_data)
}

struct DataUri<'a> {
    pub mime_type: &'a str,
    pub base64: bool,
    pub data: &'a str,
}

impl<'a> DataUri<'a> {
    fn parse(uri: &'a str) -> Result<DataUri<'a>, ()> {
        let uri = uri.strip_prefix("data:").ok_or(())?;
        let (mime_type, data) = Self::split_once(uri, ',').ok_or(())?;

        let (mime_type, base64) = match mime_type.strip_suffix(";base64") {
            Some(mime_type) => (mime_type, true),
            None => (mime_type, false),
        };

        Ok(DataUri {
            mime_type,
            base64,
            data,
        })
    }

    fn decode(&self) -> Result<Vec<u8>, base64::DecodeError> {
        if self.base64 {
            base64::Engine::decode(&base64::engine::general_purpose::STANDARD, self.data)
        } else {
            Ok(self.data.as_bytes().to_owned())
        }
    }

    fn split_once(input: &str, delimiter: char) -> Option<(&str, &str)> {
        let mut iter = input.splitn(2, delimiter);
        Some((iter.next()?, iter.next()?))
    }
}

enum ImageOrPath {
    Image {
        image: Image,
        label: GltfAssetLabel,
    },
    Path {
        path: PathBuf,
        is_srgb: bool,
        sampler_descriptor: ImageSamplerDescriptor,
        render_asset_usages: RenderAssetUsages,
    },
}

impl ImageOrPath {
    // TODO: use the threaded impl on wasm once wasm thread pool doesn't deadlock on it
    // See https://github.com/bevyengine/bevy/issues/1924 for more details
    // The taskpool use is also avoided when there is only one texture for performance reasons and
    // to avoid https://github.com/bevyengine/bevy/pull/2725
    // PERF: could this be a Vec instead? Are gltf texture indices dense?
    fn process_loaded_texture(
        self,
        load_context: &mut LoadContext,
        handles: &mut Vec<Handle<Image>>,
    ) {
        let handle = match self {
            ImageOrPath::Image { label, image } => {
                load_context.add_labeled_asset(label.to_string(), image)
            }
            ImageOrPath::Path {
                path,
                is_srgb,
                sampler_descriptor,
                render_asset_usages,
            } => load_context
                .loader()
                .with_settings(move |settings: &mut ImageLoaderSettings| {
                    settings.is_srgb = is_srgb;
                    settings.sampler = ImageSampler::Descriptor(sampler_descriptor.clone());
                    settings.asset_usage = render_asset_usages;
                })
                .load(path),
        };
        handles.push(handle);
    }
}

/// A helper structure for `load_node` that contains information about the
/// nearest ancestor animation root.
#[cfg(feature = "bevy_animation")]
#[derive(Clone)]
struct AnimationContext {
    /// The nearest ancestor animation root.
    pub root: Entity,
    /// The path to the animation root. This is used for constructing the
    /// animation target UUIDs.
    pub path: SmallVec<[Name; 8]>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MorphTargetNames {
    pub target_names: Vec<String>,
}

#[cfg(test)]
mod test {
    use std::path::Path;

    use crate::{Gltf, GltfAssetLabel, GltfNode, GltfSkin};
    use bevy_app::{App, TaskPoolPlugin};
    use bevy_asset::{
        io::{
            memory::{Dir, MemoryAssetReader},
            AssetSource, AssetSourceId,
        },
        AssetApp, AssetPlugin, AssetServer, Assets, Handle, LoadState,
    };
    use bevy_ecs::{resource::Resource, world::World};
    use bevy_log::LogPlugin;
    use bevy_mesh::skinning::SkinnedMeshInverseBindposes;
    use bevy_render::mesh::MeshPlugin;
    use bevy_scene::ScenePlugin;

    fn test_app(dir: Dir) -> App {
        let mut app = App::new();
        let reader = MemoryAssetReader { root: dir };
        app.register_asset_source(
            AssetSourceId::Default,
            AssetSource::build().with_reader(move || Box::new(reader.clone())),
        )
        .add_plugins((
            LogPlugin::default(),
            TaskPoolPlugin::default(),
            AssetPlugin::default(),
            ScenePlugin,
            MeshPlugin,
            crate::GltfPlugin::default(),
        ));
        // a primitive's material, or the default one, is a `StandardMaterial` handle
        app.init_asset::<bevy_pbr::StandardMaterial>();
        #[cfg(feature = "bevy_animation")]
        app.init_asset::<bevy_animation::AnimationClip>();

        app.finish();
        app.cleanup();

        app
    }

    const LARGE_ITERATION_COUNT: usize = 10000;

    fn run_app_until(app: &mut App, mut predicate: impl FnMut(&mut World) -> Option<()>) {
        for _ in 0..LARGE_ITERATION_COUNT {
            app.update();
            if predicate(app.world_mut()).is_some() {
                return;
            }
        }

        panic!("Ran out of loops to return `Some` from `predicate`");
    }

    fn load_gltf_into_app(gltf_path: &str, gltf: &str) -> App {
        #[expect(
            dead_code,
            reason = "This struct is used to keep the handle alive. As such, we have no need to handle the handle directly."
        )]
        #[derive(Resource)]
        struct GltfHandle(Handle<Gltf>);

        let dir = Dir::default();
        dir.insert_asset_text(Path::new(gltf_path), gltf);
        let mut app = test_app(dir);
        app.update();
        let asset_server = app.world().resource::<AssetServer>().clone();
        let handle: Handle<Gltf> = asset_server.load(gltf_path.to_string());
        let handle_id = handle.id();
        app.insert_resource(GltfHandle(handle));
        app.update();
        run_app_until(&mut app, |_world| {
            let load_state = asset_server.get_load_state(handle_id).unwrap();
            match load_state {
                LoadState::Loaded => Some(()),
                LoadState::Failed(err) => panic!("{err}"),
                _ => None,
            }
        });
        app
    }

    #[test]
    fn single_node() {
        let gltf_path = "test.gltf";
        let app = load_gltf_into_app(
            gltf_path,
            r#"
{
    "asset": {
        "version": "2.0"
    },
    "nodes": [
        {
            "name": "TestSingleNode"
        }
    ],
    "scene": 0,
    "scenes": [{ "nodes": [0] }]
}
"#,
        );
        let asset_server = app.world().resource::<AssetServer>();
        let handle = asset_server.load(gltf_path);
        let gltf_root_assets = app.world().resource::<Assets<Gltf>>();
        let gltf_node_assets = app.world().resource::<Assets<GltfNode>>();
        let gltf_root = gltf_root_assets.get(&handle).unwrap();
        assert!(gltf_root.nodes.len() == 1, "Single node");
        assert!(
            gltf_root.named_nodes.contains_key("TestSingleNode"),
            "Named node is in named nodes"
        );
        let gltf_node = gltf_node_assets
            .get(gltf_root.named_nodes.get("TestSingleNode").unwrap())
            .unwrap();
        assert_eq!(gltf_node.name, "TestSingleNode", "Correct name");
        assert_eq!(gltf_node.index, 0, "Correct index");
        assert_eq!(gltf_node.children.len(), 0, "No children");
        assert_eq!(gltf_node.asset_label(), GltfAssetLabel::Node(0));
    }

    // a KHR_animation_pointer channel, a channel with no node and one with an unknown path are
    // skipped; the clip keeps the node's translation channel
    #[cfg(feature = "bevy_animation")]
    #[test]
    fn animation_pointer_channels_are_skipped() {
        let gltf_path = "test.gltf";
        let app = load_gltf_into_app(
            gltf_path,
            r#"
{
    "asset": { "version": "2.0" },
    "extensionsUsed": ["KHR_animation_pointer"],
    "nodes": [{ "name": "Animated" }],
    "scene": 0,
    "scenes": [{ "nodes": [0] }],
    "buffers": [{
        "byteLength": 32,
        "uri": "data:application/octet-stream;base64,AAAAAAAAgD8AAAAAAAAAAAAAAAAAAIA/AACAPwAAgD8="
    }],
    "bufferViews": [
        { "buffer": 0, "byteOffset": 0, "byteLength": 8 },
        { "buffer": 0, "byteOffset": 8, "byteLength": 24 }
    ],
    "accessors": [
        { "bufferView": 0, "componentType": 5126, "count": 2, "type": "SCALAR",
          "min": [0], "max": [1] },
        { "bufferView": 1, "componentType": 5126, "count": 2, "type": "VEC3" }
    ],
    "animations": [{
        "samplers": [{ "input": 0, "output": 1 }],
        "channels": [
            { "sampler": 0, "target": { "path": "pointer", "extensions": {
                "KHR_animation_pointer": { "pointer": "/materials/0/emissiveFactor" } } } },
            { "sampler": 0, "target": { "path": "translation" } },
            { "sampler": 0, "target": { "node": 0, "path": "foo" } },
            { "sampler": 0, "target": { "node": 0, "path": "translation" } }
        ]
    }]
}
"#,
        );
        let asset_server = app.world().resource::<AssetServer>();
        let handle = asset_server.load(gltf_path);
        let gltf_root = app.world().resource::<Assets<Gltf>>().get(&handle).unwrap();
        assert_eq!(gltf_root.animations.len(), 1);
        let clips = app
            .world()
            .resource::<Assets<bevy_animation::AnimationClip>>();
        let clip = clips.get(&gltf_root.animations[0]).unwrap();
        assert_eq!(clip.curves().len(), 1, "only the node channel is kept");
    }

    /// How many curves the clip of a one-animation glTF holds, for its `samplers` and `channels`
    /// over these accessors:
    /// 0. two keyframe times;
    /// 1. two VEC3 floats;
    /// 2. two VEC4 unsigned ints;
    /// 3. two SCALAR unsigned ints;
    /// 4. one keyframe time;
    /// 5. zero VEC3 floats;
    /// 6. zero VEC4 floats;
    /// 7. zero SCALAR floats;
    /// 8. two SCALAR floats, in a bufferView with a `byteStride` of 4;
    /// 9. two VEC3 floats, in the same bufferView;
    /// 10. two VEC3 floats, as keyframe times;
    /// 11. 2^62 VEC3 floats in bufferView 1, whose extent wraps;
    /// 12. 2^62 VEC3 floats with no bufferView;
    /// 13. two VEC3 floats in bufferView 1, with 2^62 sparse values.
    #[cfg(feature = "bevy_animation")]
    fn animation_curve_count(samplers: &str, channels: &str) -> usize {
        let gltf_path = "test.gltf";
        let gltf = r#"
{
    "asset": { "version": "2.0" },
    "nodes": [{ "name": "Animated" }],
    "scene": 0,
    "scenes": [{ "nodes": [0] }],
    "buffers": [{
        "byteLength": 40,
        "uri": "data:application/octet-stream;base64,AAAAAAAAgD8AAAAAAAAAAAAAAAAAAIA/AAAAAAAAAAAAAAAAAACAPw=="
    }],
    "bufferViews": [
        { "buffer": 0, "byteOffset": 0, "byteLength": 8 },
        { "buffer": 0, "byteOffset": 8, "byteLength": 32 },
        { "buffer": 0, "byteOffset": 8, "byteLength": 32, "byteStride": 4 }
    ],
    "accessors": [
        { "bufferView": 0, "componentType": 5126, "count": 2, "type": "SCALAR",
          "min": [0], "max": [1] },
        { "bufferView": 1, "componentType": 5126, "count": 2, "type": "VEC3" },
        { "bufferView": 1, "componentType": 5125, "count": 2, "type": "VEC4" },
        { "bufferView": 1, "componentType": 5125, "count": 2, "type": "SCALAR" },
        { "bufferView": 0, "componentType": 5126, "count": 1, "type": "SCALAR",
          "min": [0], "max": [0] },
        { "bufferView": 1, "componentType": 5126, "count": 0, "type": "VEC3" },
        { "bufferView": 1, "componentType": 5126, "count": 0, "type": "VEC4" },
        { "bufferView": 1, "componentType": 5126, "count": 0, "type": "SCALAR" },
        { "bufferView": 2, "componentType": 5126, "count": 2, "type": "SCALAR" },
        { "bufferView": 2, "componentType": 5126, "count": 2, "type": "VEC3" },
        { "bufferView": 1, "componentType": 5126, "count": 2, "type": "VEC3" },
        { "bufferView": 1, "componentType": 5126, "count": 4611686018427387904, "type": "VEC3" },
        { "componentType": 5126, "count": 4611686018427387904, "type": "VEC3" },
        { "bufferView": 1, "componentType": 5126, "count": 2, "type": "VEC3", "sparse": {
            "count": 4611686018427387904,
            "indices": { "bufferView": 1, "componentType": 5125 },
            "values": { "bufferView": 1 } } }
    ],
    "animations": [{ "samplers": SAMPLERS, "channels": CHANNELS }]
}
"#
        .replace("SAMPLERS", samplers)
        .replace("CHANNELS", channels);
        let app = load_gltf_into_app(gltf_path, &gltf);
        let asset_server = app.world().resource::<AssetServer>();
        let handle = asset_server.load(gltf_path);
        let gltf_root = app.world().resource::<Assets<Gltf>>().get(&handle).unwrap();
        let clips = app
            .world()
            .resource::<Assets<bevy_animation::AnimationClip>>();
        let clip = clips.get(&gltf_root.animations[0]).unwrap();
        clip.curves().values().map(Vec::len).sum()
    }

    // `gltf` reads a rotation or weights of any other component type through `unreachable!`
    #[cfg(feature = "bevy_animation")]
    #[test]
    fn animation_outputs_of_another_component_type_are_skipped() {
        let curves = animation_curve_count(
            r#"[{ "input": 0, "output": 1 }, { "input": 0, "output": 2 },
                { "input": 0, "output": 3 }]"#,
            r#"[{ "sampler": 0, "target": { "node": 0, "path": "translation" } },
                { "sampler": 1, "target": { "node": 0, "path": "rotation" } },
                { "sampler": 2, "target": { "node": 0, "path": "weights" } }]"#,
        );
        assert_eq!(curves, 1, "only the translation is kept");
    }

    // a scale read from scalars reads past each one, a rotation from VEC3s past the last
    #[cfg(feature = "bevy_animation")]
    #[test]
    fn animation_outputs_of_another_accessor_type_are_skipped() {
        let curves = animation_curve_count(
            r#"[{ "input": 0, "output": 1 }, { "input": 0, "output": 8 }]"#,
            r#"[{ "sampler": 0, "target": { "node": 0, "path": "translation" } },
                { "sampler": 1, "target": { "node": 0, "path": "scale" } },
                { "sampler": 0, "target": { "node": 0, "path": "rotation" } }]"#,
        );
        assert_eq!(curves, 1, "only the translation is kept");
    }

    // a VEC3 every 4 bytes asserts on the short slice
    #[cfg(feature = "bevy_animation")]
    #[test]
    fn animation_accessors_with_a_short_byte_stride_are_skipped() {
        let curves = animation_curve_count(
            r#"[{ "input": 0, "output": 1 }, { "input": 0, "output": 9 }]"#,
            r#"[{ "sampler": 0, "target": { "node": 0, "path": "translation" } },
                { "sampler": 1, "target": { "node": 0, "path": "scale" } }]"#,
        );
        assert_eq!(curves, 1, "only the translation is kept");
    }

    // a single keyframe indexes the first value
    #[cfg(feature = "bevy_animation")]
    #[test]
    fn animation_outputs_with_too_few_values_are_skipped() {
        let curves = animation_curve_count(
            r#"[{ "input": 0, "output": 1 }, { "input": 4, "output": 5 },
                { "input": 4, "output": 6 }, { "input": 4, "output": 7 }]"#,
            r#"[{ "sampler": 0, "target": { "node": 0, "path": "translation" } },
                { "sampler": 1, "target": { "node": 0, "path": "translation" } },
                { "sampler": 2, "target": { "node": 0, "path": "rotation" } },
                { "sampler": 1, "target": { "node": 0, "path": "scale" } },
                { "sampler": 3, "target": { "node": 0, "path": "weights" } }]"#,
        );
        assert_eq!(curves, 1, "only the first translation is kept");
    }

    #[cfg(feature = "bevy_animation")]
    #[test]
    fn animation_inputs_other_than_float_scalars_are_skipped() {
        let curves = animation_curve_count(
            r#"[{ "input": 0, "output": 1 }, { "input": 10, "output": 1 }]"#,
            r#"[{ "sampler": 0, "target": { "node": 0, "path": "translation" } },
                { "sampler": 1, "target": { "node": 0, "path": "scale" } }]"#,
        );
        assert_eq!(curves, 1, "only the translation is kept");
    }

    // an accessor with no data is zero-filled, unless a draco primitive reads it: then the load
    // fails with an error naming the extension, which the host repairs. a file that only lists
    // the extension has nothing to repair, and loads
    #[test]
    fn accessors_without_data_fail_only_for_draco_primitives() {
        let json = |extensions_used: &str, primitive_extensions: &str| {
            r#"
{
    "asset": { "version": "2.0" },
    "extensionsUsed": EXTENSIONS_USED,
    "meshes": [{ "primitives": [{ "attributes": { "POSITION": 0 }, "extensions": PRIMITIVE }] }],
    "accessors": [{ "componentType": 5126, "count": 3, "type": "VEC3",
                    "min": [0, 0, 0], "max": [0, 0, 0] }]
}
"#
            .replace("EXTENSIONS_USED", extensions_used)
            .replace("PRIMITIVE", primitive_extensions)
        };
        let draco = r#"["KHR_draco_mesh_compression"]"#;
        let compressed =
            r#"{ "KHR_draco_mesh_compression": { "bufferView": 0, "attributes": { "POSITION": 0 } } }"#;
        assert!(super::parse_gltf(json("[]", "{}").as_bytes()).is_ok());
        assert!(
            super::parse_gltf(json(draco, "{}").as_bytes()).is_ok(),
            "draco listed, no primitive compressed"
        );
        let error = super::parse_gltf(json(draco, compressed).as_bytes())
            .err()
            .expect("a draco primitive's accessor without data fails");
        assert!(
            error.to_string().contains("KHR_draco_mesh_compression"),
            "{error}"
        );
    }

    // gltf's unchecked extent of a huge count wraps to an empty read, and bevy then indexes the
    // first value of a single keyframe; sparse indices and values are checked the same way
    #[cfg(feature = "bevy_animation")]
    #[test]
    fn animation_accessors_reading_past_their_view_are_skipped() {
        let curves = animation_curve_count(
            r#"[{ "input": 0, "output": 1 }, { "input": 4, "output": 11 },
                { "input": 4, "output": 13 }]"#,
            r#"[{ "sampler": 0, "target": { "node": 0, "path": "translation" } },
                { "sampler": 1, "target": { "node": 0, "path": "translation" } },
                { "sampler": 2, "target": { "node": 0, "path": "scale" } }]"#,
        );
        assert_eq!(curves, 1, "only the first translation is kept");
    }

    // gltf zero-fills an accessor with no bufferView by collecting `count` zeros
    #[cfg(feature = "bevy_animation")]
    #[test]
    fn animation_accessors_zero_filled_past_the_keyframes_are_skipped() {
        let curves = animation_curve_count(
            r#"[{ "input": 0, "output": 1 }, { "input": 4, "output": 12 }]"#,
            r#"[{ "sampler": 0, "target": { "node": 0, "path": "translation" } },
                { "sampler": 1, "target": { "node": 0, "path": "scale" } }]"#,
        );
        assert_eq!(curves, 1, "only the first translation is kept");
    }

    #[test]
    fn node_hierarchy_no_hierarchy() {
        let gltf_path = "test.gltf";
        let app = load_gltf_into_app(
            gltf_path,
            r#"
{
    "asset": {
        "version": "2.0"
    },
    "nodes": [
        {
            "name": "l1"
        },
        {
            "name": "l2"
        }
    ],
    "scene": 0,
    "scenes": [{ "nodes": [0] }]
}
"#,
        );
        let asset_server = app.world().resource::<AssetServer>();
        let handle = asset_server.load(gltf_path);
        let gltf_root_assets = app.world().resource::<Assets<Gltf>>();
        let gltf_node_assets = app.world().resource::<Assets<GltfNode>>();
        let gltf_root = gltf_root_assets.get(&handle).unwrap();
        let result = gltf_root
            .nodes
            .iter()
            .map(|h| gltf_node_assets.get(h).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].name, "l1");
        assert_eq!(result[0].children.len(), 0);
        assert_eq!(result[1].name, "l2");
        assert_eq!(result[1].children.len(), 0);
    }

    #[test]
    fn node_hierarchy_simple_hierarchy() {
        let gltf_path = "test.gltf";
        let app = load_gltf_into_app(
            gltf_path,
            r#"
{
    "asset": {
        "version": "2.0"
    },
    "nodes": [
        {
            "name": "l1",
            "children": [1]
        },
        {
            "name": "l2"
        }
    ],
    "scene": 0,
    "scenes": [{ "nodes": [0] }]
}
"#,
        );
        let asset_server = app.world().resource::<AssetServer>();
        let handle = asset_server.load(gltf_path);
        let gltf_root_assets = app.world().resource::<Assets<Gltf>>();
        let gltf_node_assets = app.world().resource::<Assets<GltfNode>>();
        let gltf_root = gltf_root_assets.get(&handle).unwrap();
        let result = gltf_root
            .nodes
            .iter()
            .map(|h| gltf_node_assets.get(h).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].name, "l1");
        assert_eq!(result[0].children.len(), 1);
        assert_eq!(result[1].name, "l2");
        assert_eq!(result[1].children.len(), 0);
    }

    #[test]
    fn node_hierarchy_hierarchy() {
        let gltf_path = "test.gltf";
        let app = load_gltf_into_app(
            gltf_path,
            r#"
{
    "asset": {
        "version": "2.0"
    },
    "nodes": [
        {
            "name": "l1",
            "children": [1]
        },
        {
            "name": "l2",
            "children": [2]
        },
        {
            "name": "l3",
            "children": [3, 4, 5]
        },
        {
            "name": "l4",
            "children": [6]
        },
        {
            "name": "l5"
        },
        {
            "name": "l6"
        },
        {
            "name": "l7"
        }
    ],
    "scene": 0,
    "scenes": [{ "nodes": [0] }]
}
"#,
        );
        let asset_server = app.world().resource::<AssetServer>();
        let handle = asset_server.load(gltf_path);
        let gltf_root_assets = app.world().resource::<Assets<Gltf>>();
        let gltf_node_assets = app.world().resource::<Assets<GltfNode>>();
        let gltf_root = gltf_root_assets.get(&handle).unwrap();
        let result = gltf_root
            .nodes
            .iter()
            .map(|h| gltf_node_assets.get(h).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(result.len(), 7);
        assert_eq!(result[0].name, "l1");
        assert_eq!(result[0].children.len(), 1);
        assert_eq!(result[1].name, "l2");
        assert_eq!(result[1].children.len(), 1);
        assert_eq!(result[2].name, "l3");
        assert_eq!(result[2].children.len(), 3);
        assert_eq!(result[3].name, "l4");
        assert_eq!(result[3].children.len(), 1);
        assert_eq!(result[4].name, "l5");
        assert_eq!(result[4].children.len(), 0);
        assert_eq!(result[5].name, "l6");
        assert_eq!(result[5].children.len(), 0);
        assert_eq!(result[6].name, "l7");
        assert_eq!(result[6].children.len(), 0);
    }

    #[test]
    fn node_hierarchy_cyclic() {
        let gltf_path = "test.gltf";
        let gltf_str = r#"
{
    "asset": {
        "version": "2.0"
    },
    "nodes": [
        {
            "name": "l1",
            "children": [1]
        },
        {
            "name": "l2",
            "children": [0]
        }
    ],
    "scene": 0,
    "scenes": [{ "nodes": [0] }]
}
"#;

        let dir = Dir::default();
        dir.insert_asset_text(Path::new(gltf_path), gltf_str);
        let mut app = test_app(dir);
        app.update();
        let asset_server = app.world().resource::<AssetServer>().clone();
        let handle: Handle<Gltf> = asset_server.load(gltf_path);
        let handle_id = handle.id();
        app.update();
        run_app_until(&mut app, |_world| {
            let load_state = asset_server.get_load_state(handle_id).unwrap();
            if load_state.is_failed() {
                Some(())
            } else {
                None
            }
        });
        let load_state = asset_server.get_load_state(handle_id).unwrap();
        assert!(load_state.is_failed());
    }

    #[test]
    fn node_hierarchy_missing_node() {
        let gltf_path = "test.gltf";
        let gltf_str = r#"
{
    "asset": {
        "version": "2.0"
    },
    "nodes": [
        {
            "name": "l1",
            "children": [2]
        },
        {
            "name": "l2"
        }
    ],
    "scene": 0,
    "scenes": [{ "nodes": [0] }]
}
"#;

        let dir = Dir::default();
        dir.insert_asset_text(Path::new(gltf_path), gltf_str);
        let mut app = test_app(dir);
        app.update();
        let asset_server = app.world().resource::<AssetServer>().clone();
        let handle: Handle<Gltf> = asset_server.load(gltf_path);
        let handle_id = handle.id();
        app.update();
        run_app_until(&mut app, |_world| {
            let load_state = asset_server.get_load_state(handle_id).unwrap();
            if load_state.is_failed() {
                Some(())
            } else {
                None
            }
        });
        let load_state = asset_server.get_load_state(handle_id).unwrap();
        assert!(load_state.is_failed());
    }

    #[test]
    fn skin_node() {
        let gltf_path = "test.gltf";
        let app = load_gltf_into_app(
            gltf_path,
            r#"
{
    "asset": {
        "version": "2.0"
    },
    "nodes": [
        {
            "name": "skinned",
            "skin": 0,
            "children": [1, 2]
        },
        {
            "name": "joint1"
        },
        {
            "name": "joint2"
        }
    ],
    "skins": [
        {
            "inverseBindMatrices": 0,
            "joints": [1, 2]
        }
    ],
    "buffers": [
        {
            "uri" : "data:application/gltf-buffer;base64,AACAPwAAAAAAAAAAAAAAAAAAAAAAAIA/AAAAAAAAAAAAAAAAAAAAAAAAgD8AAAAAAAAAAAAAAAAAAAAAAACAPwAAgD8AAAAAAAAAAAAAAAAAAAAAAACAPwAAAAAAAAAAAAAAAAAAAAAAAIA/AAAAAAAAAAAAAIC/AAAAAAAAgD8=",
            "byteLength" : 128
        }
    ],
    "bufferViews": [
        {
            "buffer": 0,
            "byteLength": 128
        }
    ],
    "accessors": [
        {
            "bufferView" : 0,
            "componentType" : 5126,
            "count" : 2,
            "type" : "MAT4"
        }
    ],
    "scene": 0,
    "scenes": [{ "nodes": [0] }]
}
"#,
        );
        let asset_server = app.world().resource::<AssetServer>();
        let handle = asset_server.load(gltf_path);
        let gltf_root_assets = app.world().resource::<Assets<Gltf>>();
        let gltf_node_assets = app.world().resource::<Assets<GltfNode>>();
        let gltf_skin_assets = app.world().resource::<Assets<GltfSkin>>();
        let gltf_inverse_bind_matrices = app
            .world()
            .resource::<Assets<SkinnedMeshInverseBindposes>>();
        let gltf_root = gltf_root_assets.get(&handle).unwrap();

        assert_eq!(gltf_root.skins.len(), 1);
        assert_eq!(gltf_root.nodes.len(), 3);

        let skin = gltf_skin_assets.get(&gltf_root.skins[0]).unwrap();
        assert_eq!(skin.joints.len(), 2);
        assert_eq!(skin.joints[0], gltf_root.nodes[1]);
        assert_eq!(skin.joints[1], gltf_root.nodes[2]);
        assert!(gltf_inverse_bind_matrices.contains(&skin.inverse_bind_matrices));

        let skinned_node = gltf_node_assets.get(&gltf_root.nodes[0]).unwrap();
        assert_eq!(skinned_node.name, "skinned");
        assert_eq!(skinned_node.children.len(), 2);
        assert_eq!(skinned_node.skin.as_ref(), Some(&gltf_root.skins[0]));
    }

    /// `json` parsed as the loader parses it, then through `prefer_extension_sources`.
    fn parse_basisu(json: &str) -> gltf::Gltf {
        super::prefer_extension_sources(super::parse_gltf(json.as_bytes()).unwrap())
    }

    /// The image index texture `texture` samples.
    fn sampled_image(gltf: &gltf::Gltf, texture: usize) -> Option<usize> {
        let texture = gltf.document.textures().nth(texture).unwrap();
        texture.source().map(|image| image.index())
    }

    #[test]
    fn required_basisu_texture_without_source_samples_its_ktx2() {
        let gltf = parse_basisu(
            r#"{"asset":{"version":"2.0"},
                "extensionsUsed":["KHR_texture_basisu"],
                "extensionsRequired":["KHR_texture_basisu"],
                "images":[{"uri":"albedo.ktx2","mimeType":"image/ktx2"}],
                "textures":[{"extensions":{"KHR_texture_basisu":{"source":0}}}]}"#,
        );
        assert_eq!(sampled_image(&gltf, 0), Some(0));
    }

    #[test]
    fn basisu_texture_with_a_fallback_keeps_it() {
        // the ktx2 may be ETC1S, which the host can't transcode; the png always decodes
        let gltf = parse_basisu(
            r#"{"asset":{"version":"2.0"},
                "extensionsUsed":["KHR_texture_basisu"],
                "images":[{"uri":"albedo.png"},{"uri":"albedo.ktx2","mimeType":"image/ktx2"}],
                "textures":[{"source":0,"extensions":{"KHR_texture_basisu":{"source":1}}}]}"#,
        );
        assert_eq!(sampled_image(&gltf, 0), Some(0));
    }

    #[test]
    fn out_of_range_basisu_source_leaves_no_image() {
        let gltf = parse_basisu(
            r#"{"asset":{"version":"2.0"},
                "extensionsUsed":["KHR_texture_basisu"],
                "extensionsRequired":["KHR_texture_basisu"],
                "images":[{"uri":"albedo.ktx2","mimeType":"image/ktx2"}],
                "textures":[{"extensions":{"KHR_texture_basisu":{"source":5}}}]}"#,
        );
        // no image: `load_image` registers the placeholder under the texture label
        assert_eq!(sampled_image(&gltf, 0), None);
    }

    #[test]
    fn required_webp_and_dds_textures_without_source_sample_their_image() {
        let gltf = parse_basisu(
            r#"{"asset":{"version":"2.0"},
                "extensionsUsed":["EXT_texture_webp","MSFT_texture_dds"],
                "extensionsRequired":["EXT_texture_webp","MSFT_texture_dds"],
                "images":[{"uri":"albedo.webp","mimeType":"image/webp"},{"uri":"normal.dds"}],
                "textures":[{"extensions":{"EXT_texture_webp":{"source":0}}},
                            {"extensions":{"MSFT_texture_dds":{"source":1}}}]}"#,
        );
        assert_eq!(sampled_image(&gltf, 0), Some(0));
        assert_eq!(sampled_image(&gltf, 1), Some(1));
    }

    #[test]
    fn basisu_is_picked_over_webp_on_one_texture() {
        let gltf = parse_basisu(
            r#"{"asset":{"version":"2.0"},
                "extensionsUsed":["KHR_texture_basisu","EXT_texture_webp"],
                "extensionsRequired":["KHR_texture_basisu","EXT_texture_webp"],
                "images":[{"uri":"albedo.webp","mimeType":"image/webp"},
                          {"uri":"albedo.ktx2","mimeType":"image/ktx2"}],
                "textures":[{"extensions":{"EXT_texture_webp":{"source":0},
                                           "KHR_texture_basisu":{"source":1}}}]}"#,
        );
        assert_eq!(sampled_image(&gltf, 0), Some(1));
    }

    #[test]
    fn texture_without_basisu_is_untouched() {
        let gltf = parse_basisu(
            r#"{"asset":{"version":"2.0"},
                "images":[{"uri":"a.png"},{"uri":"b.png"}],
                "textures":[{"source":1}]}"#,
        );
        assert_eq!(sampled_image(&gltf, 0), Some(1));
    }

    #[test]
    fn dequantizes_khr_mesh_quantization() {
        use bevy_mesh::{Mesh, VertexAttributeValues};

        let mut bin = Vec::new();
        // POSITION: i16 VEC3, padded to a 4-byte stride.
        for p in [[0i16, 0, 0], [2, 0, 0], [0, 3, 0]] {
            p.iter().for_each(|c| bin.extend(c.to_le_bytes()));
            bin.extend([0; 2]);
        }
        // NORMAL: normalized i8 VEC3, padded.
        for _ in 0..3 {
            bin.extend([0, 0, 127, 0]);
        }
        // TANGENT: normalized i16 VEC4; -32768 clamps to -1.
        for _ in 0..3 {
            [i16::MAX, 0, 0, i16::MIN]
                .iter()
                .for_each(|c| bin.extend(c.to_le_bytes()));
        }
        // TEXCOORD_0: normalized i8 VEC2, padded.
        for uv in [[0i8, 0], [127, 0], [0, 127]] {
            bin.extend([uv[0] as u8, uv[1] as u8, 0, 0]);
        }
        [0u16, 1, 2]
            .iter()
            .for_each(|i| bin.extend(i.to_le_bytes()));
        bin.extend([0; 2]);

        let uri = format!(
            "data:application/octet-stream;base64,{}",
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &bin)
        );
        let gltf = r#"
{
    "asset": { "version": "2.0" },
    "extensionsUsed": ["KHR_mesh_quantization"],
    "extensionsRequired": ["KHR_mesh_quantization"],
    "buffers": [{ "uri": "BIN_URI", "byteLength": 80 }],
    "bufferViews": [
        { "buffer": 0, "byteOffset": 0, "byteLength": 24, "byteStride": 8, "target": 34962 },
        { "buffer": 0, "byteOffset": 24, "byteLength": 12, "byteStride": 4, "target": 34962 },
        { "buffer": 0, "byteOffset": 36, "byteLength": 24, "target": 34962 },
        { "buffer": 0, "byteOffset": 60, "byteLength": 12, "byteStride": 4, "target": 34962 },
        { "buffer": 0, "byteOffset": 72, "byteLength": 6, "target": 34963 }
    ],
    "accessors": [
        { "bufferView": 0, "componentType": 5122, "count": 3, "type": "VEC3", "min": [0, 0, 0], "max": [2, 3, 0] },
        { "bufferView": 1, "componentType": 5120, "normalized": true, "count": 3, "type": "VEC3" },
        { "bufferView": 2, "componentType": 5122, "normalized": true, "count": 3, "type": "VEC4" },
        { "bufferView": 3, "componentType": 5120, "normalized": true, "count": 3, "type": "VEC2" },
        { "bufferView": 4, "componentType": 5123, "count": 3, "type": "SCALAR" }
    ],
    "meshes": [{ "primitives": [{
        "attributes": { "POSITION": 0, "NORMAL": 1, "TANGENT": 2, "TEXCOORD_0": 3 },
        "indices": 4
    }] }],
    "nodes": [{ "mesh": 0 }],
    "scenes": [{ "nodes": [0] }]
}
"#
        .replace("BIN_URI", &uri);

        let app = load_gltf_into_app("quantized.gltf", &gltf);
        let (_, mesh) = app
            .world()
            .resource::<Assets<Mesh>>()
            .iter()
            .next()
            .unwrap();
        let float3 = |id: bevy_mesh::MeshVertexAttribute| match mesh.attribute(id) {
            Some(VertexAttributeValues::Float32x3(values)) => values.clone(),
            other => panic!("{id:?} is not Float32x3: {other:?}"),
        };
        assert_eq!(
            float3(Mesh::ATTRIBUTE_POSITION),
            [[0.0, 0.0, 0.0], [2.0, 0.0, 0.0], [0.0, 3.0, 0.0]]
        );
        assert_eq!(float3(Mesh::ATTRIBUTE_NORMAL), [[0.0, 0.0, 1.0]; 3]);
        match mesh.attribute(Mesh::ATTRIBUTE_TANGENT) {
            Some(VertexAttributeValues::Float32x4(values)) => {
                assert_eq!(*values, [[1.0, 0.0, 0.0, -1.0]; 3]);
            }
            other => panic!("tangents are not Float32x4: {other:?}"),
        }
        match mesh.attribute(Mesh::ATTRIBUTE_UV_0) {
            Some(VertexAttributeValues::Float32x2(values)) => {
                assert_eq!(*values, [[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]]);
            }
            other => panic!("uvs are not Float32x2: {other:?}"),
        }
    }

    #[test]
    fn an_image_by_uri_is_named_from_its_textures_settings() {
        use super::{GltfImagePath, GltfImageSettings, GltfUris};
        use bevy_asset::RenderAssetUsages;
        use bevy_image::ImageAddressMode;
        use std::sync::Arc;

        let gltf = super::parse_gltf(
            br#"{
                "asset": {"version": "2.0"},
                "images": [{"uri": "tex.png"}],
                "samplers": [{"wrapS": 10497, "wrapT": 10497}, {"wrapS": 33071, "wrapT": 33071}],
                "textures": [
                    {"source": 0, "sampler": 0},
                    {"source": 0, "sampler": 1},
                    {"source": 0, "sampler": 1}
                ],
                "materials": [{"normalTexture": {"index": 2}}]
            }"#,
        )
        .unwrap();
        let linear_textures = super::get_linear_textures(&gltf.document);
        let image_path: GltfImagePath = Arc::new(|path, settings: &GltfImageSettings| {
            path.join(format!(
                "{:?}-{}-{:?}",
                settings.sampler.address_mode_u, settings.is_srgb, settings.asset_usage
            ))
        });
        let named = GltfUris {
            resolver: None,
            image_path: Some(&image_path),
            linear_textures: &linear_textures,
            asset_usage: RenderAssetUsages::RENDER_WORLD,
        };
        let plain = GltfUris {
            image_path: None,
            ..named
        };
        let parent = Path::new("models");
        let textures: Vec<_> = gltf.document.textures().collect();
        let path =
            |uris: GltfUris, texture: usize| uris.image(&textures[texture], parent, "tex.png");

        let usage = RenderAssetUsages::RENDER_WORLD;
        let expected = |wrap: ImageAddressMode, is_srgb: bool| {
            Path::new("models/tex.png").join(format!("{wrap:?}-{is_srgb}-{usage:?}"))
        };
        assert_eq!(path(named, 0), expected(ImageAddressMode::Repeat, true));
        assert_eq!(path(named, 1), expected(ImageAddressMode::ClampToEdge, true));
        assert_eq!(path(named, 2), expected(ImageAddressMode::ClampToEdge, false));
        for texture in 0..3 {
            assert_eq!(path(plain, texture), Path::new("models/tex.png"));
        }
    }
}
