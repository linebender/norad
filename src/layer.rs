use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

#[cfg(feature = "rayon")]
use rayon::prelude::*;

use serde::Deserialize;

use crate::data_request::LayerFilter;
use crate::error::{FontLoadError, GlifLoadError, LayerLoadError, LayerWriteError, NamingError};
use crate::font::{FormatVersion, MetaInfo};
use crate::font_reader::LayerIndex;
use crate::font_sink::FontSink;
use crate::font_source::FontSource;
use crate::shared_types::Color;
use crate::Name;
use crate::{util, Glyph, Plist, WriteOptions};

static CONTENTS_FILE: &str = "contents.plist";
static LAYER_INFO_FILE: &str = "layerinfo.plist";

pub(crate) static LAYER_CONTENTS_FILE: &str = "layercontents.plist";
pub(crate) static DEFAULT_LAYER_NAME: &str = "public.default";
pub(crate) static DEFAULT_GLYPHS_DIRNAME: &str = "glyphs";

/// The ordered list of [`Layer`] objects within a UFO.
///
/// A layer set always includes a default layer, and may also include additional
/// layers.
///
/// Corresponds to [`layercontents.plist`](https://unifiedfontobject.org/versions/ufo3/layercontents.plist/).
#[derive(Debug, Clone)]
pub struct LayerContents {
    /// A collection of [`Layer`]s.  The first [`Layer`] is the default.
    layers: Vec<Layer>,
    /// A set of lowercased layer paths (excluding the default layer, as it is
    /// always unique) for clash detection. This relies on Layer.path being
    /// immutable.
    path_set: HashSet<String>,
}

impl PartialEq for LayerContents {
    fn eq(&self, other: &Self) -> bool {
        // Ignore path_set as an implementation detail. I hope this does not
        // lead to observable differences in behavior when reading from disk vs.
        // recreating it in memory...
        self.layers == other.layers
    }
}

#[allow(clippy::len_without_is_empty)] // never empty
impl LayerContents {
    /// Returns a [`LayerContents`] with the layers in `index` admitted by `filter`.
    ///
    /// `index` must be in `layercontents.plist` order.
    pub(crate) fn load(
        source: &dyn FontSource,
        index: &[LayerIndex],
        filter: &LayerFilter,
    ) -> Result<LayerContents, FontLoadError> {
        let mut layers: Vec<_> = index
            .iter()
            .filter(|layer| filter.should_load(&layer.name, &layer.path))
            .map(|layer| {
                Layer::load_from_contents(
                    source,
                    &layer.path,
                    layer.name.clone(),
                    layer.contents.clone(),
                )
                .map_err(|source| FontLoadError::Layer {
                    name: layer.name.to_string(),
                    path: layer.path.clone(),
                    source: Box::new(source),
                })
            })
            .collect::<Result<_, _>>()?;
        // We always need a default layer, so add an empty placeholder if none
        // was loaded.
        //
        // We don't do this if the default layer was explicitly requested (via
        // `all`/`default_layer`) but is absent from the UFO: in that case we
        // want the lookup below to fail with `MissingDefaultLayer`, instead of
        // masking a malformed UFO with an empty layer.
        let has_default_layer =
            layers.iter().any(|l| l.path.to_str() == Some(DEFAULT_GLYPHS_DIRNAME));
        if !has_default_layer && !filter.includes_default_layer() {
            layers.push(Layer::default());
        }

        // move the default layer to the front
        let default_idx = layers
            .iter()
            .position(|l| l.path.to_str() == Some(DEFAULT_GLYPHS_DIRNAME))
            .ok_or(FontLoadError::MissingDefaultLayer)?;
        layers.rotate_left(default_idx);

        Ok(LayerContents { layers, path_set: HashSet::new() })
    }

    /// Returns the number of layers in the set.
    ///
    /// This is always non-zero.
    pub fn len(&self) -> usize {
        self.layers.len()
    }

    /// Returns a reference to a layer, by name.
    pub fn get(&self, name: &str) -> Option<&Layer> {
        self.layers.iter().find(|l| &*l.name == name)
    }

    /// Returns a mutable reference to a layer, by name.
    pub fn get_mut(&mut self, name: &str) -> Option<&mut Layer> {
        self.layers.iter_mut().find(|l| &*l.name == name)
    }

    /// Returns a reference to the default layer.
    pub fn default_layer(&self) -> &Layer {
        debug_assert!(self.layers[0].path() == Path::new(DEFAULT_GLYPHS_DIRNAME));
        &self.layers[0]
    }

    /// Returns a mutable reference to the default layer.
    pub fn default_layer_mut(&mut self) -> &mut Layer {
        debug_assert!(self.layers[0].path() == Path::new(DEFAULT_GLYPHS_DIRNAME));
        &mut self.layers[0]
    }

    /// Returns an iterator over all layers.
    pub fn iter(&self) -> impl Iterator<Item = &Layer> {
        self.layers.iter()
    }

    /// Returns a mutable iterator over all layers.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut Layer> {
        self.layers.iter_mut()
    }

    /// Returns an iterator over the names of all layers.
    pub fn names(&self) -> impl Iterator<Item = &Name> {
        self.layers.iter().map(|l| &l.name)
    }

    /// Returns a new layer with the given name.
    pub fn new_layer(&mut self, name: &str) -> Result<&mut Layer, NamingError> {
        if name == DEFAULT_LAYER_NAME {
            Err(NamingError::ReservedName)
        } else if self.layers.iter().any(|l| l.name == name) {
            Err(NamingError::Duplicate(name.into()))
        } else {
            let name = Name::new(name).map_err(|_| NamingError::Invalid(name.into()))?;
            let path = util::default_file_name_for_layer_name(&name, &self.path_set);
            let layer = Layer::new(name, path);
            self.path_set.insert(layer.path.to_string_lossy().to_lowercase());
            self.layers.push(layer);
            Ok(self.layers.last_mut().unwrap())
        }
    }

    /// Returns a mutable reference to a layer, by name, creating the layer if it doesn't exist
    pub fn get_or_create_layer(&mut self, name: &str) -> Result<&mut Layer, NamingError> {
        let index = self.layers.iter().position(|l| l.name.as_str() == name);
        match index {
            Some(its_here) => Ok(&mut self.layers[its_here]),
            None => self.new_layer(name),
        }
    }

    /// Remove a layer.
    ///
    /// The default layer cannot be removed.
    pub fn remove(&mut self, name: &str) -> Option<Layer> {
        let removed_layer = self
            .layers
            .iter()
            .skip(1)
            .position(|l| l.name.as_ref() == name)
            .map(|idx| self.layers.remove(idx + 1));

        if let Some(layer) = &removed_layer {
            self.path_set.remove(&layer.path.to_string_lossy().to_lowercase());
        }

        removed_layer
    }

    /// Rename a layer.
    ///
    /// If `overwrite` is true, and a layer with the new name exists, it will
    /// be replaced.
    ///
    /// Returns an error if `overwrite` is false but a layer with the new
    /// name exists, if no layer with the old name exists, if the new name
    /// is not a valid [`Name`] or when anything but the default layer should
    /// be renamed to "public.default".
    pub fn rename_layer(
        &mut self,
        old: &str,
        new: &str,
        overwrite: bool,
    ) -> Result<(), NamingError> {
        if !overwrite && self.get(new).is_some() {
            Err(NamingError::Duplicate(new.into()))
        } else if self.get(old).is_none() {
            Err(NamingError::Missing(old.into()))
        } else if new == DEFAULT_LAYER_NAME && self.layers[0].name != old {
            Err(NamingError::ReservedName)
        } else {
            let name = Name::new(new)?;
            if overwrite {
                self.remove(&name);
            }

            // Dance around the borrow checker by using indices instead of references.
            let layer_pos = self.layers.iter().position(|l| l.name.as_ref() == old).unwrap();
            // Only non-default layers can change path...
            if layer_pos != 0 {
                let old_path = self.layers[layer_pos].path.to_string_lossy().to_lowercase();
                self.path_set.remove(&old_path);
                let new_path = crate::util::default_file_name_for_layer_name(&name, &self.path_set);
                self.path_set.insert(new_path.to_string_lossy().to_lowercase());
                self.layers[layer_pos].path = new_path;
            }
            // ... but all can change name.
            self.layers[layer_pos].name = name;

            Ok(())
        }
    }

    /// Retains the default layer, and any layers allowed by the predicate.
    ///
    /// In other words, remove all layers `l` for which `predicate(&l)` returns `false`.
    /// This method operates in place, visiting each layer exactly once in the
    /// original order, and preserves the order of the retained layers.
    ///
    /// For more information, see [`Vec::retain`].
    pub fn retain<F>(&mut self, mut predicate: F)
    where
        F: FnMut(&Layer) -> bool,
    {
        self.layers.retain(|layer| layer.is_default() || predicate(layer));
    }

    /// Removes any layers that contain no glyphs
    pub fn remove_empty_layers(&mut self) {
        self.retain(|l| !l.is_empty());
    }
}

/// Returns the `(name, directory)` pairs listed in `layercontents.plist`, in file order.
///
/// UFO v1 and v2 have a single `glyphs` directory; for v3 the file is required.
///
/// A v1 or v2 UFO's `layercontents.plist` is ignored, as ufoLib does: some
/// tools (such as AFDKO) leave one behind that doesn't list the default layer.
pub(crate) fn read_layer_contents(
    source: &dyn FontSource,
    meta: &MetaInfo,
) -> Result<Vec<(Name, PathBuf)>, FontLoadError> {
    if meta.format_version != FormatVersion::V3 {
        return Ok(vec![(
            Name::new_raw(DEFAULT_LAYER_NAME),
            PathBuf::from(DEFAULT_GLYPHS_DIRNAME),
        )]);
    }
    let data = source
        .try_read(Path::new(LAYER_CONTENTS_FILE))
        .ok_or(FontLoadError::MissingLayerContentsFile)?
        .map_err(FontLoadError::AccessUfoDir)?;
    plist::from_bytes(&data)
        .map_err(|source| FontLoadError::ParsePlist { name: LAYER_CONTENTS_FILE, source })
}

impl Default for LayerContents {
    fn default() -> Self {
        let layers = vec![Layer::default()];
        LayerContents { layers, path_set: HashSet::new() }
    }
}

/// A [UFO layer], corresponding to a 'glyphs' sub-directory.
///
/// Conceptually, a layer is just a collection of glyphs.
///
/// [UFO layer]: http://unifiedfontobject.org/versions/ufo3/glyphs/
#[derive(Debug, Clone, PartialEq)]
pub struct Layer {
    pub(crate) glyphs: BTreeMap<Name, Glyph>,
    pub(crate) name: Name,
    pub(crate) path: PathBuf,
    contents: BTreeMap<Name, PathBuf>,
    /// A set of lowercased glif file names (excluding the default layer, as it
    /// is always unique) for clash detection.
    path_set: HashSet<String>,
    /// An optional color, specified in the layer's [`layerinfo.plist`][info].
    ///
    /// [info]: https://unifiedfontobject.org/versions/ufo3/glyphs/layerinfo.plist/
    pub color: Option<Color>,
    /// Optional lib data for this layer.
    ///
    /// An empty lib is not serialized.
    pub lib: Plist,
}

impl Layer {
    /// Returns a new [`Layer`] with the provided `name` and `path`.
    ///
    /// The `path` argument will be the directory within the UFO that the layer
    /// is saved.
    pub(crate) fn new(name: Name, path: PathBuf) -> Self {
        Layer {
            glyphs: BTreeMap::new(),
            name,
            path,
            contents: BTreeMap::new(),
            path_set: HashSet::new(),
            color: None,
            lib: Default::default(),
        }
    }

    /// Returns a new [`Layer`] that is loaded from `path` with the provided `name`.
    ///
    /// You generally shouldn't need this; instead prefer to load all layers
    /// with [`LayerContents::load`] and then get the layer you need from there.
    #[cfg(test)]
    pub(crate) fn load(path: impl AsRef<Path>, name: &str) -> Result<Layer, LayerLoadError> {
        let path = path.as_ref();
        // The path points to the layer directory (e.g. "testdata/font.ufo/glyphs").
        // We need a FontSource rooted at the parent, and the layer_dir is the last component.
        let parent = path.parent().unwrap_or(path);
        let layer_dir = Path::new(path.file_name().unwrap());
        let name = Name::new_raw(name);
        let contents = Layer::read_contents(&parent, layer_dir)?;
        Layer::load_from_contents(&parent, layer_dir, name, contents)
    }

    /// Reads the `contents.plist` of the layer at `layer_dir`.
    pub(crate) fn read_contents(
        source: &dyn FontSource,
        layer_dir: &Path,
    ) -> Result<BTreeMap<Name, PathBuf>, LayerLoadError> {
        let contents_data = source
            .try_read(&layer_dir.join(CONTENTS_FILE))
            .ok_or(LayerLoadError::MissingContentsFile)?
            .map_err(LayerLoadError::Io)?;
        plist::from_bytes(&contents_data)
            .map_err(|source| LayerLoadError::ParsePlist { name: CONTENTS_FILE, source })
    }

    /// Parses the glyph stored at `glif_path` within `layer_dir`.
    ///
    /// The glyph is given `name` (its `contents.plist` key), whatever the
    /// `.glif` file says.
    pub(crate) fn load_one_glyph(
        source: &dyn FontSource,
        layer_dir: &Path,
        name: &Name,
        glif_path: &Path,
    ) -> Result<Glyph, GlifLoadError> {
        let data = source.read(&layer_dir.join(glif_path)).map_err(GlifLoadError::Io)?;
        let mut glyph = Glyph::parse(&data)?;
        glyph.name = name.clone();
        Ok(glyph)
    }

    /// Loads every glyph in `contents`, and the layer's `layerinfo.plist`.
    pub(crate) fn load_from_contents(
        source: &dyn FontSource,
        layer_dir: &Path,
        name: Name,
        contents: BTreeMap<Name, PathBuf>,
    ) -> Result<Layer, LayerLoadError> {
        let path_set = contents.values().map(|p| p.to_string_lossy().to_lowercase()).collect();

        #[cfg(feature = "rayon")]
        let iter = contents.par_iter();
        #[cfg(not(feature = "rayon"))]
        let iter = contents.iter();

        let glyphs = iter
            .map(|(name, glyph_path)| {
                Self::load_one_glyph(source, layer_dir, name, glyph_path)
                    .map(|glyph| (name.clone(), glyph))
                    .map_err(|source| LayerLoadError::Glyph {
                        name: name.to_string(),
                        path: layer_dir.join(glyph_path),
                        source,
                    })
            })
            .collect::<Result<_, _>>()?;

        let layerinfo_rel = layer_dir.join(LAYER_INFO_FILE);
        let (color, lib) = match source.try_read(&layerinfo_rel) {
            Some(data) => Self::parse_layer_info(&data.map_err(LayerLoadError::Io)?)?,
            None => (None, Plist::new()),
        };

        let path = layer_dir.into();

        Ok(Layer { glyphs, name, path, contents, path_set, color, lib })
    }

    fn parse_layer_info(data: &[u8]) -> Result<(Option<Color>, Plist), LayerLoadError> {
        // Pluck apart the data found in the file, as we want to insert it into `Layer`.
        #[derive(Deserialize)]
        struct LayerInfoHelper {
            color: Option<Color>,
            #[serde(default)]
            lib: Plist,
        }
        let layerinfo: LayerInfoHelper = plist::from_bytes(data)
            .map_err(|source| LayerLoadError::ParsePlist { name: LAYER_INFO_FILE, source })?;
        Ok((layerinfo.color, layerinfo.lib))
    }

    fn layerinfo_to_sink_if_needed(
        &self,
        layer_dir: &Path,
        sink: &dyn FontSink,
        options: &WriteOptions,
    ) -> Result<(), LayerWriteError> {
        if self.color.is_none() && self.lib.is_empty() {
            return Ok(());
        }

        let mut dict = plist::dictionary::Dictionary::new();

        if let Some(c) = &self.color {
            dict.insert("color".into(), c.to_rgba_string().into());
        }
        if !self.lib.is_empty() {
            dict.insert("lib".into(), self.lib.clone().into());
        }

        util::recursive_sort_plist_keys(&mut dict);

        crate::write::write_xml_to_sink(sink, &layer_dir.join(LAYER_INFO_FILE), &dict, options)
            .map_err(LayerWriteError::LayerInfo)
    }

    /// Serialize this layer to the given path with the default
    /// [`WriteOptions`] serialization format configuration.
    #[cfg(test)]
    pub(crate) fn save(&self, path: impl AsRef<Path>) -> Result<(), LayerWriteError> {
        let options = WriteOptions::default();
        let path = path.as_ref();
        self.write_with_options(Path::new(""), &path, &options)
    }

    /// Serialize this layer to the given [`FontSink`] with a custom
    /// [`WriteOptions`] serialization format configuration.
    ///
    /// `layer_dir` is the layer's directory, relative to the sink root.
    pub(crate) fn write_with_options(
        &self,
        layer_dir: &Path,
        sink: &dyn FontSink,
        opts: &WriteOptions,
    ) -> Result<(), LayerWriteError> {
        crate::write::write_xml_to_sink(sink, &layer_dir.join(CONTENTS_FILE), &self.contents, opts)
            .map_err(LayerWriteError::Contents)?;

        self.layerinfo_to_sink_if_needed(layer_dir, sink, opts)?;

        #[cfg(feature = "rayon")]
        let iter = self.contents.par_iter();
        #[cfg(not(feature = "rayon"))]
        let mut iter = self.contents.iter();

        iter.try_for_each(|(name, glyph_path)| {
            let glyph = self.glyphs.get(name).expect("all glyphs in contents must exist.");
            let glyph_path = layer_dir.join(glyph_path);
            glyph.write_with_options(&glyph_path, sink, opts).map_err(|source| {
                LayerWriteError::Glyph { name: glyph.name.to_string(), path: glyph_path, source }
            })
        })
    }

    /// Returns the number of [`Glyph`]s in the layer.
    pub fn len(&self) -> usize {
        self.glyphs.len()
    }

    /// Returns `true` if this layer contains no glyphs.
    pub fn is_empty(&self) -> bool {
        self.glyphs.is_empty()
    }

    /// Returns `true` if this layer is the default layer.
    ///
    /// The default layer can have any name, but always uses the "glyphs"
    /// directory.
    pub fn is_default(&self) -> bool {
        self.path == Path::new(DEFAULT_GLYPHS_DIRNAME)
    }

    /// Returns the name of the layer.
    ///
    /// This can only be mutated through the [`LayerContents`].
    pub fn name(&self) -> &Name {
        &self.name
    }

    /// Returns the directory path of this layer.
    ///
    /// This cannot be mutated; it is either provided when the layer
    /// is loaded, or we will create it for you. Maybe this is bad? We can talk
    /// about it, if you like.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Gets the given key's corresponding entry in the map for in-place manipulation.
    pub fn entry(&mut self, glyph: Name) -> std::collections::btree_map::Entry<'_, Name, Glyph> {
        self.glyphs.entry(glyph)
    }

    /// Returns a reference to the glyph with the given name, if it exists.
    pub fn get_glyph(&self, glyph: &str) -> Option<&Glyph> {
        self.glyphs.get(glyph)
    }

    /// Returns a mutable reference to the glyph with the given name, if it exists.
    pub fn get_glyph_mut(&mut self, glyph: &str) -> Option<&mut Glyph> {
        self.glyphs.get_mut(glyph)
    }

    /// Returns `true` if this layer contains a glyph with this `name`.
    pub fn contains_glyph(&self, name: &str) -> bool {
        self.glyphs.contains_key(name)
    }

    /// Adds or updates the given glyph.
    ///
    /// If the glyph does not previously exist, the filename is calculated from
    /// the glyph's name.
    pub fn insert_glyph(&mut self, glyph: impl Into<Glyph>) {
        let glyph = glyph.into();
        if !self.contents.contains_key(&glyph.name) {
            let path = crate::util::default_file_name_for_glyph_name(&glyph.name, &self.path_set);
            self.path_set.insert(path.to_string_lossy().to_lowercase());
            self.contents.insert(glyph.name.clone(), path);
        }
        self.glyphs.insert(glyph.name.clone(), glyph);
    }

    /// Remove all glyphs in the layer. Leave color and the lib untouched.
    pub fn clear(&mut self) {
        self.contents.clear();
        self.path_set.clear();
        self.glyphs.clear();
    }

    /// Remove the named glyph from this layer and return it, if it exists.
    pub fn remove_glyph(&mut self, name: &str) -> Option<Glyph> {
        if let Some(path) = self.contents.remove(name) {
            self.path_set.remove(&path.to_string_lossy().to_lowercase());
        }
        self.glyphs.remove(name)
    }

    /// Rename a glyph.
    ///
    /// If `overwrite` is true, and a glyph with the new name exists, it will
    /// be replaced.
    ///
    /// Returns an error if `overwrite` is false but a glyph with the new
    /// name exists, or if no glyph with the old name exists, or if the new
    /// name is not a valid [`Name`].
    pub fn rename_glyph(
        &mut self,
        old: &str,
        new: &str,
        overwrite: bool,
    ) -> Result<(), NamingError> {
        if !overwrite && self.glyphs.contains_key(new) {
            Err(NamingError::Duplicate(new.into()))
        } else if !self.glyphs.contains_key(old) {
            Err(NamingError::Missing(old.into()))
        } else {
            let name = Name::new(new).map_err(|_| NamingError::Invalid(new.into()))?;
            let mut g = self.remove_glyph(old).unwrap();
            g.name = name;
            self.insert_glyph(g);
            Ok(())
        }
    }

    /// Returns an iterator over the glyphs in this layer.
    pub fn iter(&self) -> impl Iterator<Item = &Glyph> + '_ {
        self.glyphs.values()
    }

    /// Returns an iterator over the glyphs in this layer, mutably.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut Glyph> {
        self.glyphs.values_mut()
    }

    /// Retains only the elements specified by the predicate.
    ///
    /// In other words, remove all pairs `(k, v)` for which `f(&k, &mut v)` returns `false`.
    /// The elements are visited in unsorted (and unspecified) order.
    pub fn retain(&mut self, mut f: impl FnMut(&Name, &mut Glyph) -> bool) {
        let contents = &mut self.contents;
        let path_set = &mut self.path_set;
        self.glyphs.retain(|name, glyph| {
            let keep = f(name, glyph);
            if !keep {
                if let Some(path) = contents.remove(name) {
                    path_set.remove(&path.to_string_lossy().to_lowercase());
                }
            }
            keep
        });
    }

    /// Returns the path to the .glif file of a given glyph `name`.
    ///
    /// The returned path is relative to the path of the current layer.
    pub fn get_path(&self, name: &str) -> Option<&Path> {
        self.contents.get(name).map(PathBuf::as_path)
    }
}

impl Default for Layer {
    fn default() -> Self {
        Layer::new(Name::new_raw(DEFAULT_LAYER_NAME), DEFAULT_GLYPHS_DIRNAME.into())
    }
}

#[cfg(test)]
mod tests {
    use crate::{Codepoints, DataRequest};

    use super::*;
    use std::fs;
    use std::path::Path;
    use tempfile::TempDir;

    fn load_filtered(ufo_path: &Path, request: &DataRequest) -> LayerContents {
        let index =
            crate::font_reader::read_layer_index(&ufo_path, &MetaInfo::default(), &request.layers)
                .unwrap();
        LayerContents::load(&ufo_path, &index, &request.layers).unwrap()
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn load_layer() {
        let layer_path = "testdata/MutatorSansLightWide.ufo/glyphs";
        assert!(Path::new(layer_path).exists(), "missing test data. Did you `git submodule init`?");
        let layer = Layer::load(layer_path, DEFAULT_LAYER_NAME).unwrap();
        assert_eq!(layer.color.as_ref().unwrap(), &Color::new(1.0, 0.75, 0.0, 0.7).unwrap());
        assert_eq!(
            layer.lib.get("com.typemytype.robofont.segmentType").unwrap().as_string().unwrap(),
            "curve"
        );
        let glyph = layer.get_glyph("A").expect("failed to load glyph 'A'");
        assert_eq!(glyph.height, 0.);
        assert_eq!(glyph.width, 1190.);
        assert_eq!(glyph.codepoints, Codepoints::new(['A']));
    }

    #[test]
    fn load_write_layerinfo() {
        let layer_path = "testdata/MutatorSansLightWide.ufo/glyphs";
        assert!(Path::new(layer_path).exists(), "missing test data. Did you `git submodule init`?");
        let mut layer = Layer::load(layer_path, DEFAULT_LAYER_NAME).unwrap();

        layer.color.replace(Color::new(0.5, 0.5, 0.5, 0.5).unwrap());
        layer.lib.insert(
            "com.typemytype.robofont.segmentType".into(),
            plist::Value::String("test".into()),
        );

        let temp_dir = TempDir::new().unwrap();
        let dir = temp_dir.path().join("glyphs");
        layer.save(&dir).unwrap();
        let layer2 = Layer::load(&dir, DEFAULT_LAYER_NAME).unwrap();

        assert_eq!(layer2.color.as_ref().unwrap(), &Color::new(0.5, 0.5, 0.5, 0.5).unwrap());
        assert_eq!(
            layer2.lib.get("com.typemytype.robofont.segmentType").unwrap().as_string().unwrap(),
            "test"
        );
    }

    #[test]
    fn skip_writing_empty_layerinfo() {
        let mut layer = Layer::default();
        let temp_dir = TempDir::new().unwrap();
        let dir = temp_dir.path().join("glyphs");

        layer.save(&dir).unwrap();
        assert!(!dir.join("layerinfo.plist").exists());

        fs::remove_dir_all(&dir).unwrap();
        layer.lib = Plist::new();
        layer.save(&dir).unwrap();
        assert!(!dir.join("layerinfo.plist").exists());
    }

    #[test]
    fn delete() {
        let layer_path = "testdata/MutatorSansLightWide.ufo/glyphs";
        let mut layer = Layer::load(layer_path, DEFAULT_LAYER_NAME).unwrap();
        layer.remove_glyph("A");
        if let Some(glyph) = layer.get_glyph("A") {
            panic!("{glyph:?}");
        }

        if let Some(path) = layer.get_path("A") {
            panic!("{path:?}");
        }
    }

    #[test]
    fn retain_glyphs_updates_contents() {
        let layer_path = "testdata/MutatorSansLightWide.ufo/glyphs";
        let mut layer = Layer::load(layer_path, DEFAULT_LAYER_NAME).unwrap();
        layer.retain(|name, _| name.starts_with('A'));

        assert!(layer.get_glyph("B").is_none());
        assert!(layer.get_path("B").is_none());
        assert!(layer.get_path("A").is_some());

        // Saving trips an assert if `contents` lists glyphs that were removed.
        let temp_dir = TempDir::new().unwrap();
        let dir = temp_dir.path().join("glyphs");
        layer.save(&dir).unwrap();
        let layer2 = Layer::load(&dir, DEFAULT_LAYER_NAME).unwrap();
        assert_eq!(layer2.len(), layer.len());
        assert!(layer2.iter().all(|g| g.name().starts_with('A')));

        // A glyph re-added after removal must get its old file name back.
        layer.insert_glyph(Glyph::new("B"));
        assert_eq!(layer.get_path("B").unwrap().as_os_str(), "B_.glif");
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn set_glyph() {
        let layer_path = "testdata/MutatorSansLightWide.ufo/glyphs";
        let mut layer = Layer::load(layer_path, DEFAULT_LAYER_NAME).unwrap();
        let mut glyph = Glyph::new("A");
        glyph.width = 69.;
        layer.insert_glyph(glyph);
        let glyph = layer.get_glyph("A").expect("failed to load glyph 'A'");
        assert_eq!(glyph.width, 69.);
    }

    #[test]
    fn layer_creation() {
        let mut ufo = crate::Font::load("testdata/MutatorSansLightWide.ufo").unwrap();

        let default_layer = ufo.layers.get_mut("foreground").unwrap();
        assert!(!default_layer.is_empty());
        default_layer.clear();

        let background_layer = ufo.layers.get_mut("background").unwrap();
        assert!(!background_layer.is_empty());
        background_layer.clear();

        let misc_layer = ufo.layers.new_layer("misc").unwrap();
        assert!(misc_layer.is_empty());
        misc_layer.insert_glyph(Glyph::new("A"));

        assert!(ufo.default_layer().is_empty());
        assert!(ufo.layers.get("background").unwrap().is_empty());
        assert_eq!(
            ufo.layers
                .get("misc")
                .unwrap()
                .iter()
                .map(|g| g.name.to_string())
                .collect::<Vec<String>>(),
            vec!["A".to_string()]
        );
    }

    #[test]
    fn layer_get_or_create() {
        let mut ufo = crate::Font::load("testdata/MutatorSansLightWide.ufo").unwrap();
        assert_eq!(
            ufo.layers.len(),
            2,
            "number of layers in test data MutatorSansLightWide changed"
        );

        let result = ufo.layers.get_or_create_layer("background");
        assert!(result.is_ok());
        assert_eq!(ufo.layers.len(), 2);

        let result = ufo.layers.get_or_create_layer("middleground");
        assert!(result.is_ok());
        assert_eq!(ufo.layers.len(), 3, "new layer wasn't created");
        assert!(
            ufo.layers.layers.iter().any(|layer| layer.name().as_str() == "foreground"),
            "new layer was created with the wrong name"
        );

        let result = ufo.layers.get_or_create_layer("\t");
        assert!(matches!(result, Err(NamingError::Invalid(_))));
        assert_eq!(ufo.layers.len(), 3);

        let result = ufo.layers.get_or_create_layer(DEFAULT_LAYER_NAME);
        assert!(matches!(result, Err(NamingError::ReservedName)));
        assert_eq!(ufo.layers.len(), 3);
    }

    #[test]
    fn rename_layer() {
        let mut layer_set = LayerContents::default();

        // Non-default layers can be renamed and get a new path.
        layer_set.new_layer("aaa").unwrap();
        assert_eq!(layer_set.get("aaa").unwrap().path().as_os_str(), "glyphs.aaa");

        layer_set.rename_layer("aaa", "bbb", false).unwrap();
        assert!(layer_set.get("aaa").is_none());
        assert_eq!(layer_set.get("bbb").unwrap().path().as_os_str(), "glyphs.bbb");

        layer_set.rename_layer("bbb", "aaa", false).unwrap();
        assert_eq!(layer_set.get("aaa").unwrap().path().as_os_str(), "glyphs.aaa");
        assert!(layer_set.get("bbb").is_none());
    }

    #[test]
    fn rename_layer_overwrite() {
        let mut layer_set = LayerContents::default();

        // Non-default layers can be renamed and get a new path.
        layer_set.new_layer("aaa").unwrap();
        layer_set.new_layer("bbb").unwrap();
        assert_eq!(layer_set.get("aaa").unwrap().path().as_os_str(), "glyphs.aaa");
        assert_eq!(layer_set.get("bbb").unwrap().path().as_os_str(), "glyphs.bbb");

        layer_set.rename_layer("aaa", "bbb", true).unwrap();
        assert!(layer_set.get("aaa").is_none());
        assert_eq!(layer_set.get("bbb").unwrap().path().as_os_str(), "glyphs.bbb");

        layer_set.rename_layer("bbb", "aaa", false).unwrap();
        assert_eq!(layer_set.get("aaa").unwrap().path().as_os_str(), "glyphs.aaa");
        assert!(layer_set.get("bbb").is_none());
    }

    #[test]
    #[should_panic(expected = "Reserved")]
    fn rename_layer_nondefault_default() {
        let mut layer_set = LayerContents::default();

        layer_set.rename_layer("public.default", "foreground", false).unwrap();

        // "public.default" is the reserved name for the actual default layer.
        layer_set.new_layer("aaa").unwrap();
        layer_set.rename_layer("aaa", "public.default", true).unwrap();
    }

    #[test]
    fn rename_default_layer() {
        let mut layer_set = LayerContents::default();

        // The default layer can be renamed but the path stays the same.
        layer_set.rename_layer("public.default", "aaa", false).unwrap();

        assert_eq!(*layer_set.default_layer().name(), "aaa");
        assert_eq!(layer_set.default_layer().path().as_os_str(), "glyphs");

        // Renaming back must work.
        layer_set.rename_layer("aaa", "public.default", false).unwrap();

        assert_eq!(*layer_set.default_layer().name(), "public.default");
        assert_eq!(layer_set.default_layer().path().as_os_str(), "glyphs");

        layer_set.rename_layer("public.default", "aaa", false).unwrap();

        assert_eq!(*layer_set.default_layer().name(), "aaa");
        assert_eq!(layer_set.default_layer().path().as_os_str(), "glyphs");
    }

    #[test]
    fn rename_default_layer_overwrite() {
        let mut layer_set = LayerContents::default();

        // The default layer can be renamed but the path stays the same.
        layer_set.new_layer("aaa").unwrap();
        layer_set.rename_layer("public.default", "aaa", true).unwrap();

        assert_eq!(*layer_set.default_layer().name(), "aaa");
        assert_eq!(layer_set.default_layer().path().as_os_str(), "glyphs");
        assert!(layer_set.get("public.default").is_none());

        // Renaming back must work.
        layer_set.rename_layer("aaa", "public.default", true).unwrap();

        assert_eq!(*layer_set.default_layer().name(), "public.default");
        assert_eq!(layer_set.default_layer().path().as_os_str(), "glyphs");
        assert!(layer_set.get("aaa").is_none());

        layer_set.new_layer("aaa").unwrap();
        layer_set.rename_layer("public.default", "aaa", true).unwrap();

        assert_eq!(*layer_set.default_layer().name(), "aaa");
        assert_eq!(layer_set.default_layer().path().as_os_str(), "glyphs");
        assert!(layer_set.get("public.default").is_none());
    }

    #[test]
    fn layerset_duplicate_paths() {
        let mut layer_set = LayerContents::default();

        layer_set.new_layer("Ab").unwrap();
        assert_eq!(layer_set.get("Ab").unwrap().path().as_os_str(), "glyphs.A_b");

        layer_set.new_layer("a_b").unwrap();
        assert_eq!(layer_set.get("a_b").unwrap().path().as_os_str(), "glyphs.a_b01");

        layer_set.remove("Ab");
        layer_set.new_layer("Ab").unwrap();
        assert_eq!(layer_set.get("Ab").unwrap().path().as_os_str(), "glyphs.A_b");
    }

    #[test]
    fn layer_duplicate_paths() {
        let mut layer = Layer::default();

        layer.insert_glyph(Glyph::new("Ab"));
        assert_eq!(layer.contents.get("Ab").unwrap().as_os_str(), "A_b.glif");

        layer.insert_glyph(Glyph::new("a_b"));
        assert_eq!(layer.contents.get("a_b").unwrap().as_os_str(), "a_b01.glif");

        layer.remove_glyph("Ab");
        layer.insert_glyph(Glyph::new("Ab"));
        assert_eq!(layer.contents.get("Ab").unwrap().as_os_str(), "A_b.glif");
    }

    #[test]
    fn test_filter() {
        let ufo_path = Path::new("testdata/MutatorSansLightWide.ufo");

        let request = DataRequest::all();
        let layerset = load_filtered(ufo_path, &request);
        assert_eq!(layerset.len(), 2);
        assert_eq!(layerset.default_layer().len(), 48);

        let request = DataRequest::none();
        let layerset = load_filtered(ufo_path, &request);
        // default layer is always present
        assert_eq!(layerset.len(), 1);
        assert_eq!(layerset.default_layer().len(), 0);

        let request = DataRequest::none().default_layer(true);
        let layerset = load_filtered(ufo_path, &request);
        assert_eq!(layerset.len(), 1);
        assert_eq!(layerset.default_layer().len(), 48);

        // all is overridden by default_layer
        let request = DataRequest::all().default_layer(true);
        let layerset = load_filtered(ufo_path, &request);
        // default layer is always present
        assert_eq!(layerset.len(), 1);
        assert_eq!(layerset.default_layer().len(), 48);

        let layer_name = String::from("background");
        let request = DataRequest::none().filter_layers(|name, _path| name == layer_name);
        let layerset = load_filtered(ufo_path, &request);
        // default layer is always present
        assert_eq!(layerset.len(), 2);
        assert_eq!(layerset.default_layer().len(), 0);

        let bglayer = layerset.get("background").unwrap();
        assert_eq!(bglayer.len(), 1);
    }

    /// A custom filter that admits the default layer (by name or by path)
    /// must not also get a synthesized empty placeholder pushed alongside it.
    ///
    /// Regression test for a bug where a custom filter admitting the UFO's
    /// real default layer would still get an empty `Layer::default()` pushed
    /// on top, since the check only looked at `all`/`load_default`, not at
    /// what the filter actually admitted. That produced two layers pointing
    /// at the `glyphs` directory, and on save the empty one could clobber the
    /// real one's `contents.plist`.
    #[test]
    fn test_filter_admits_default_layer_no_duplicate() {
        let ufo_path = "testdata/MutatorSansLightWide.ufo";
        // the default layer in this UFO is named "foreground"
        let by_name = DataRequest::none().filter_layers(|name, _path| name == "foreground");
        let by_path = DataRequest::none().filter_layers(|_name, path| path == Path::new("glyphs"));

        for (filter, request) in [("by name", by_name), ("by path", by_path)] {
            let font = crate::Font::load_requested_data(ufo_path, request).unwrap();

            let glyphs_dir_layers: Vec<_> =
                font.layers.iter().filter(|l| l.path() == Path::new("glyphs")).collect();
            assert_eq!(
                glyphs_dir_layers.len(),
                1,
                "filter {filter}: expected exactly one layer with the default glyphs directory"
            );
            assert_eq!(font.layers.default_layer().len(), 48, "filter {filter}");

            let dir = TempDir::new().unwrap();
            let save_path = dir.path().join("Test.ufo");
            font.save(&save_path).unwrap();

            let reloaded = crate::Font::load(&save_path).unwrap();
            assert_eq!(reloaded.layers.default_layer().len(), 48, "filter {filter}");
        }
    }

    #[test]
    fn test_retain() {
        let mut layers = LayerContents {
            layers: vec![
                Layer::default(),
                Layer::new(Name::new("fizz").unwrap(), PathBuf::new()),
                Layer::new(Name::new("buzz").unwrap(), PathBuf::new()),
                Layer::new(Name::new("fizzbuzz").unwrap(), PathBuf::new()),
            ],
            ..Default::default()
        };
        layers.rename_layer("public.default", "foreground", false).unwrap();

        layers.retain(|l| l.name().starts_with("fizz"));

        assert_eq!(layers.len(), 3, "wrong number of layers deleted");
        let names = layers.iter().map(|l| l.name().as_str()).collect::<Vec<_>>();
        assert_eq!(names.as_slice(), &["foreground", "fizz", "fizzbuzz"]);
    }

    #[test]
    // Saves test from failing to compile with druid enabled
    fn test_remove_empty_layers() {
        let mut layers = LayerContents {
            layers: vec![
                Layer::default(),
                Layer {
                    name: Name::new("fizz").unwrap(),
                    glyphs: maplit::btreemap! {
                        Name::new("a").unwrap() => Glyph::new("a"),
                    },
                    ..Default::default()
                },
                Layer {
                    name: Name::new("buzz").unwrap(),
                    glyphs: maplit::btreemap! {
                        Name::new("b").unwrap() => Glyph::new("b"),
                    },
                    ..Default::default()
                },
                Layer::new(Name::new("fizzbuzz").unwrap(), PathBuf::new()),
            ],
            ..Default::default()
        };

        layers.remove_empty_layers();

        assert_eq!(layers.len(), 3, "wrong number of layers deleted");
        let names = layers.iter().map(|l| l.name().as_str()).collect::<Vec<_>>();
        assert_eq!(names.as_slice(), &[DEFAULT_LAYER_NAME, "fizz", "buzz"]);
    }
}
