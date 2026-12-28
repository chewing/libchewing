//! Abstract input method editors.

use std::{
    any::Any,
    cmp::{max, min},
    fmt::Debug,
    fs::{self, File},
    hash::{BuildHasher, Hasher, RandomState},
    io::{BufReader, BufWriter},
    ops::Deref,
    ops::Range,
    path::PathBuf,
};

use bstr::ByteSlice;
use log::{debug, error, info, warn};
use scoped_error::{ErrorExt, bail, expect_error, impl_context_error};

pub use self::{abbrev::AbbrevTable, selection::symbol::SymbolSelector};
use self::{
    composition_editor::CompositionEditor,
    keybind::Prefix,
    selection::{phrase::PhraseSelector, symbol::SpecialSymbolSelector},
    zhuyin_layout::{KeyBehavior, Standard, SyllableEditor},
};
use crate::{
    conversion::{
        ChewingEngine, ConversionEngine, ConvertCtx, Decoder, Interval, LatticeBuilder, Outcome,
        RuleFilter, Selection, SelectionKind, SimpleEngine, Symbol, full_width_symbol_input,
        special_symbol_input,
    },
    dictionary::{CompositeDict, LookupStrategy, StringTable, WordId},
    editor::{action::Action, keybind::Keybinding},
    input::{
        KeyState, KeyboardEvent,
        keycode::{KEY_LEFT, KEY_RIGHT, KEY_SPACE},
        keysym::*,
    },
    lm::{LoadMode, StaticDict, StaticLm},
    path::SearchPath,
    user::{UserDict, UserHistory, migrate_v3_to_v4, should_migrate_from_v3},
    zhuyin::Syllable,
};

mod abbrev;
pub mod action;
mod composition_editor;
pub mod keybind;
mod selection;
pub mod zhuyin_layout;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LanguageMode {
    Chinese,
    English,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CharacterForm {
    Halfwidth,
    Fullwidth,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserPhraseAddDirection {
    Forward,
    Backward,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConversionEngineKind {
    SimpleEngine,
    ChewingEngine,
    FuzzyChewingEngine,
}

#[derive(Debug, Clone, Copy)]
pub struct EditorOptions {
    pub easy_symbol_input: bool,
    pub esc_clear_all_buffer: bool,
    pub space_is_select_key: bool,
    pub cycle_first_n_selects: usize,
    pub auto_shift_cursor: bool,
    pub phrase_choice_rearward: bool,
    pub disable_auto_learn_phrase: bool,
    pub auto_learn_new_words: bool,
    pub auto_learn_user_history: bool,
    pub auto_commit_threshold: usize,
    pub auto_commit_symbols: bool,
    pub candidates_per_page: usize,
    pub language_mode: LanguageMode,
    pub character_form: CharacterForm,
    pub user_phrase_add_dir: UserPhraseAddDirection,
    pub conversion_engine: ConversionEngineKind,
    pub auto_fullwidth_symbols: bool,
    pub enable_fullwidth_toggle_key: bool,
    pub sort_candidates_by_frequency: bool,
    pub auto_snapshot_selections: bool,
    pub auto_wrap_cursor: bool,
    pub keep_invalid_zhuyin: bool,
}

impl Default for EditorOptions {
    fn default() -> Self {
        Self {
            easy_symbol_input: false,
            esc_clear_all_buffer: false,
            space_is_select_key: false,
            cycle_first_n_selects: 0,
            auto_shift_cursor: false,
            phrase_choice_rearward: false,
            disable_auto_learn_phrase: false,
            auto_learn_new_words: false,
            auto_learn_user_history: true,
            auto_commit_threshold: 250,
            auto_commit_symbols: true,
            candidates_per_page: 10,
            language_mode: LanguageMode::Chinese,
            character_form: CharacterForm::Halfwidth,
            user_phrase_add_dir: UserPhraseAddDirection::Forward,
            conversion_engine: ConversionEngineKind::ChewingEngine,
            auto_fullwidth_symbols: true,
            enable_fullwidth_toggle_key: true,
            sort_candidates_by_frequency: false,
            auto_snapshot_selections: false,
            auto_wrap_cursor: false,
            keep_invalid_zhuyin: false,
        }
    }
}

/// The internal state of the editor.
trait State: Any + Debug {
    /// Transits the state to next state with the key event.
    fn next(&mut self, shared: &mut SharedState, ev: KeyboardEvent) -> Transition;

    fn spin_ignore(&self) -> Transition {
        Transition::Spin(EditorKeyBehavior::Ignore)
    }
    fn spin_absorb(&self) -> Transition {
        Transition::Spin(EditorKeyBehavior::Absorb)
    }
    fn spin_bell(&self) -> Transition {
        Transition::Spin(EditorKeyBehavior::Bell)
    }
}

#[derive(Debug)]
enum Transition {
    ToState(Box<dyn State>),
    RetryWith(Box<dyn State>),
    Spin(EditorKeyBehavior),
}

/// Indicates the state change of the editor.
#[derive(Debug, Copy, Clone, PartialEq)]
pub enum EditorKeyBehavior {
    /// The key has no effect so it was ignored.
    Ignore,
    /// The key caused a conversion update.
    Commit,
    /// The key is an error.
    Bell,
    /// The key changed the editing state so was absorbed.
    Absorb,
}

#[derive(Debug)]
pub struct Editor {
    shared: SharedState,
    state: Box<dyn State>,
}

#[derive(Debug)]
pub(crate) struct SharedState {
    // static_words_path: PathBuf,
    // static_dict_path: PathBuf,
    user_datadir: Option<PathBuf>,
    // static_words: StringTable,
    // static_dict: StaticDict,
    com: CompositionEditor,
    syl: Box<dyn SyllableEditor>,
    conv: Box<dyn ConversionEngine>,
    string_table: StringTable,
    dict: CompositeDict,
    decoder: Decoder,
    abbr: AbbrevTable,
    keybindings: Vec<Keybinding>,
    sym_sel: SymbolSelector,
    options: EditorOptions,
    last_key_behavior: EditorKeyBehavior,

    dirty_level: u16,
    nth_conversion: usize,
    commit_buffer: String,
    notice_buffer: String,
}

impl Editor {
    pub fn chewing(
        search_path: Option<String>,
        userpath: Option<String>,
    ) -> Result<Editor, NewEditorError> {
        expect_error("Failed to initialize new chewing Editor", || {
            let sp = match (search_path, userpath) {
                (Some(s), Some(u)) => SearchPath::from_system_path_and_user_path(&s, &u),
                (Some(s), None) => SearchPath::from_system_path_and_env(&s),
                (None, Some(u)) => SearchPath::from_user_path_and_env(&u),
                (None, None) => SearchPath::from_env(),
            };

            let static_dict_path = sp
                .find_file("static_dict.bin")
                .ok_or("Failed to find static_dict.bin file")?;
            let static_words_path = sp
                .find_file("static_words.bin")
                .ok_or("Failed to find static_words.bin file")?;
            let static_lm_path = sp
                .find_file("static_lm.bin")
                .ok_or("Failed to find static_lm.bin file")?;

            let static_dict = StaticDict::open(&static_dict_path)?;
            let mut string_table = StringTable::open_bin(&static_words_path)?;

            let lm = StaticLm::from_reader(
                BufReader::new(File::open(&static_lm_path)?),
                // Lazy mode is too slow for now
                LoadMode::Lazy,
            )?;

            if let Some(up) = sp.user_datadir() {
                if should_migrate_from_v3(up) {
                    migrate_v3_to_v4(up)?;
                }
            }

            let user_datadir = sp.user_versioned_path();

            if let Some(vp) = &user_datadir
                && !vp.exists()
            {
                let _ = fs::create_dir_all(vp);
            }

            let mut user_dict_path = sp.find_user_file("user_dict.csv");
            if user_dict_path.is_none() {
                if let Some(path) = sp.user_file_path("user_dict.csv") {
                    if let Err(err) = UserDict::init(path) {
                        error!("{}", err.report());
                    }
                }
                // try again
                user_dict_path = sp.find_user_file("user_dict.csv");
            }
            let user_dict = match user_dict_path {
                Some(path) => match UserDict::open(&path, &mut string_table) {
                    Ok(dict) => dict,
                    Err(err) => {
                        error!("{}", err.report());
                        UserDict::new()
                    }
                },
                None => UserDict::new(),
            };

            let mut history_dict_path = sp.find_user_file("history_dict.bin");
            if history_dict_path.is_none() {
                if let Some(path) = sp.user_file_path("history_dict.bin") {
                    if let Err(err) = UserHistory::init(path) {
                        error!("{}", err.report());
                    }
                }
                // try again
                history_dict_path = sp.find_user_file("history_dict.bin");
            }
            let hist_dict = match history_dict_path {
                Some(path) => match UserHistory::open(&path, &mut string_table) {
                    Ok(dict) => dict,
                    Err(err) => {
                        error!("{}", err.report());
                        UserHistory::new()
                    }
                },
                None => UserHistory::new(),
            };

            let composite_dict = CompositeDict::new(static_dict, hist_dict, user_dict);

            let word_lattice_builder = LatticeBuilder {
                strategy: LookupStrategy::Standard,
            };
            let decoder = Decoder {
                lm,
                lambda: Decoder::LAMBDA,
            };

            let mut rule_filter = RuleFilter::new();
            rule_filter.enable();
            let conversion_engine = Box::new(ChewingEngine {
                word_lattice_builder,
                decoder: decoder.clone(),
                rule_filter,
            });

            let abbrev = match sp.find_file("swkb.dat") {
                Some(swkb_dat) => AbbrevTable::open(swkb_dat)?,
                None => AbbrevTable::new(),
            };
            let sym_sel = match sp.find_file("symbols.dat") {
                Some(symbols_dat) => SymbolSelector::open(symbols_dat)?,
                None => SymbolSelector::new(b"".as_slice())?,
            };

            let editor = Editor::new(
                user_datadir,
                conversion_engine,
                string_table,
                composite_dict,
                decoder,
                abbrev,
                sym_sel,
            );
            Ok(editor)
        })
    }

    pub fn new(
        user_datadir: Option<PathBuf>,
        conv: Box<dyn ConversionEngine>,
        string_table: StringTable,
        dict: CompositeDict,
        decoder: Decoder,
        abbr: AbbrevTable,
        sym_sel: SymbolSelector,
    ) -> Editor {
        Editor {
            shared: SharedState {
                user_datadir,
                com: CompositionEditor::default(),
                syl: Box::new(Standard::new()),
                conv,
                string_table,
                dict,
                decoder,
                abbr,
                keybindings: Self::keybindings_default(),
                sym_sel,
                options: EditorOptions::default(),
                last_key_behavior: EditorKeyBehavior::Absorb,
                dirty_level: 0,
                nth_conversion: 0,
                commit_buffer: String::new(),
                notice_buffer: String::new(),
            },
            state: Box::new(Entering),
        }
    }

    pub fn fallback() -> Editor {
        EditorBuilder::new().build()
    }

    pub fn keybindings_default() -> Vec<Keybinding> {
        vec![
            Keybinding {
                prefix: Prefix::Any,
                trigger: KeyboardEvent::builder()
                    .code(KEY_LEFT)
                    .ksym(SYM_LEFT)
                    .build(),
                action: Action::MoveCursorLeft,
                param: None,
            },
            Keybinding {
                prefix: Prefix::Any,
                trigger: KeyboardEvent::builder()
                    .code(KEY_RIGHT)
                    .ksym(SYM_RIGHT)
                    .build(),
                action: Action::MoveCursorRight,
                param: None,
            },
            Keybinding {
                prefix: Prefix::Any,
                trigger: KeyboardEvent::builder()
                    .code(KEY_SPACE)
                    .ksym(SYM_SPACE)
                    .build(),
                action: Action::QuickSelect,
                param: None,
            },
        ]
    }

    pub fn set_syllable_editor(&mut self, syl: Box<dyn SyllableEditor>) {
        self.shared.syl = syl;
        info!("Set syllable editor: {}", self.shared.syl);
    }
    pub fn set_conversion_engine(&mut self, engine: Box<dyn ConversionEngine>) {
        self.shared.conv = engine;
        info!("Set conversion engine: {:?}", self.shared.conv);
    }
    pub fn clear(&mut self) {
        self.state = Box::new(Entering);
        self.shared.clear();
    }
    pub fn ack(&mut self) {
        self.shared.commit_buffer.clear();
    }
    pub fn clear_composition_editor(&mut self) {
        self.shared.com.clear();
    }
    pub fn clear_syllable_editor(&mut self) {
        self.shared.syl.clear();
    }
    pub fn cursor(&self) -> usize {
        // TODO: maintain actual cursor affinity
        self.shared.src_cursor()
    }

    // TODO: deprecate other direct set methods
    pub fn editor_options(&self) -> EditorOptions {
        self.shared.options
    }
    pub fn set_editor_options<F>(&mut self, update_op: F)
    where
        F: FnOnce(&mut EditorOptions),
    {
        let old = self.shared.options;
        update_op(&mut self.shared.options);
        if self.shared.options.language_mode != old.language_mode {
            self.cancel_entering_syllable();
        }
        if self.shared.options.conversion_engine != old.conversion_engine {
            let mut rule_filter = RuleFilter::new();
            rule_filter.enable();
            self.shared.conv = match self.shared.options.conversion_engine {
                ConversionEngineKind::SimpleEngine => Box::new(SimpleEngine),
                ConversionEngineKind::ChewingEngine => Box::new(ChewingEngine {
                    word_lattice_builder: LatticeBuilder {
                        strategy: LookupStrategy::Standard,
                    },
                    decoder: self.shared.decoder.clone(),
                    rule_filter,
                }),
                ConversionEngineKind::FuzzyChewingEngine => Box::new(ChewingEngine {
                    word_lattice_builder: LatticeBuilder {
                        strategy: LookupStrategy::FuzzyPartialPrefix,
                    },
                    decoder: self.shared.decoder.clone(),
                    rule_filter,
                }),
            }
        }
    }
    pub fn entering_syllable(&self) -> bool {
        !self.shared.syl.is_empty()
    }
    pub fn syllable_buffer(&self) -> Syllable {
        self.shared.syl.read()
    }
    pub fn syllable_buffer_display(&self) -> String {
        self.shared
            .syl
            .key_seq()
            .unwrap_or_else(|| self.shared.syl.read().to_string())
    }
    pub fn symbols(&self) -> &[Symbol] {
        self.shared.com.symbols()
    }
    pub fn user_dict(&self) -> &UserDict {
        &self.shared.dict.user_dict
    }
    pub fn string_table(&self) -> &StringTable {
        &self.shared.string_table
    }
    pub fn learn_phrase(
        &mut self,
        syllables: &[Syllable],
        phrase: &str,
    ) -> Result<(), EditorError> {
        self.shared.learn_phrase(syllables, phrase)
    }
    pub fn unlearn_phrase(
        &mut self,
        syllables: &[Syllable],
        phrase: &str,
    ) -> Result<(), EditorError> {
        self.shared.unlearn_phrase(syllables, phrase)
    }
    /// All candidates after current page
    pub fn paginated_candidates(&self) -> Result<Vec<String>, EditorError> {
        expect_error("Unable to return paginated candidate list", || {
            let any = self.state.as_ref() as &dyn Any;
            if let Some(selecting) = any.downcast_ref::<Selecting>() {
                Ok(selecting
                    .candidates(&self.shared)
                    .into_iter()
                    .skip(selecting.page_no * self.shared.options.candidates_per_page)
                    .collect())
            } else {
                bail!("Editor is not in selecting state");
            }
        })
    }
    pub fn all_candidates(&self) -> Result<Vec<String>, EditorError> {
        expect_error("Unable to return candidate list", || {
            let any = self.state.as_ref() as &dyn Any;
            if let Some(selecting) = any.downcast_ref::<Selecting>() {
                Ok(selecting.candidates(&self.shared))
            } else {
                bail!("Editor is not in selecting state");
            }
        })
    }
    pub fn current_page_no(&self) -> Result<usize, EditorError> {
        expect_error("Unable to return current page number", || {
            let any = self.state.as_ref() as &dyn Any;
            if let Some(selecting) = any.downcast_ref::<Selecting>() {
                Ok(selecting.page_no)
            } else {
                bail!("Editor is not in selecting state");
            }
        })
    }
    pub fn total_page(&self) -> Result<usize, EditorError> {
        expect_error("Unable to return total page number", || {
            let any = self.state.as_ref() as &dyn Any;
            if let Some(selecting) = any.downcast_ref::<Selecting>() {
                Ok(selecting.total_page(&self.shared))
            } else {
                bail!("Editor is not in selecting state");
            }
        })
    }
    pub fn select(&mut self, n: usize) -> Result<(), EditorError> {
        expect_error("Unable to select candidate", || {
            let any = self.state.as_mut() as &mut dyn Any;
            let selecting = match any.downcast_mut::<Selecting>() {
                Some(selecting) => selecting,
                None => bail!("Editor is not in selecting state"),
            };
            match selecting.select(&mut self.shared, n) {
                Transition::ToState(to_state) => {
                    self.shared.last_key_behavior = EditorKeyBehavior::Absorb;
                    self.state = to_state;
                }
                Transition::RetryWith(_) => {
                    error!("Unexpected RetryWith transition from Selecting");
                    self.shared.last_key_behavior = EditorKeyBehavior::Bell;
                }
                Transition::Spin(behavior) => self.shared.last_key_behavior = behavior,
            }
            if self.shared.last_key_behavior == EditorKeyBehavior::Absorb {
                self.shared.try_auto_commit();
            }
            if self.shared.last_key_behavior == EditorKeyBehavior::Bell {
                bail!("Editor is not in selecting state");
            } else {
                Ok(())
            }
        })
    }
    pub fn cancel_selecting(&mut self) -> Result<(), EditorError> {
        expect_error("Unable to cancel select candidate", || {
            if self.is_selecting() {
                self.shared.cancel_selecting();
                self.state = Box::new(Entering);
                Ok(())
            } else {
                bail!("Editor is not in selecting state");
            }
        })
    }
    pub fn cancel_entering_syllable(&mut self) {
        self.shared.syl.clear();
        self.state = Box::new(Entering);
    }
    pub fn last_key_behavior(&self) -> EditorKeyBehavior {
        self.shared.last_key_behavior
    }
    pub fn is_entering(&self) -> bool {
        let any = self.state.as_ref() as &dyn Any;
        any.is::<Entering>()
    }
    pub fn is_selecting(&self) -> bool {
        let any = self.state.as_ref() as &dyn Any;
        any.is::<Selecting>()
    }
    pub fn intervals(&self) -> Vec<Interval> {
        self.shared.conversion()
    }
    pub fn len(&self) -> usize {
        // TODO cache computation
        self.shared.conversion().iter().map(|it| it.len()).sum()
    }
    pub fn is_empty(&self) -> bool {
        self.shared.com.is_empty()
    }
    pub fn hypotheses(&self) -> Vec<Outcome> {
        self.shared.hypotheses()
    }
    /// TODO: doc, rename this to `render`?
    pub fn display(&self) -> String {
        self.shared.display()
    }
    // TODO: decide the return type
    pub fn display_commit(&self) -> &str {
        &self.shared.commit_buffer
    }
    pub fn commit(&mut self) -> Result<(), EditorError> {
        expect_error("Unable to commit input", || {
            if self.shared.com.is_empty() {
                bail!("Commit buffer is empty");
            }
            self.shared.commit();
            Ok(())
        })
    }
    pub fn has_next_selection_point(&self) -> bool {
        let any = self.state.as_ref() as &dyn Any;
        if let Some(s) = any.downcast_ref::<Selecting>() {
            match &s.sel {
                Selector::Phrase(s) => s.next_selection_point(&self.shared.dict).is_some(),
                Selector::Symbol(_) => false,
                Selector::SpecialSymmbol(_) => false,
            }
        } else {
            false
        }
    }
    pub fn has_prev_selection_point(&self) -> bool {
        let any = self.state.as_ref() as &dyn Any;
        if let Some(s) = any.downcast_ref::<Selecting>() {
            match &s.sel {
                Selector::Phrase(s) => s.prev_selection_point(&self.shared.dict).is_some(),
                Selector::Symbol(_) => false,
                Selector::SpecialSymmbol(_) => false,
            }
        } else {
            false
        }
    }
    pub fn jump_to_next_selection_point(&mut self) -> Result<(), EditorError> {
        expect_error("Unable to set selection poiont", || {
            let any = self.state.as_mut() as &mut dyn Any;
            if let Some(s) = any.downcast_mut::<Selecting>() {
                match &mut s.sel {
                    Selector::Phrase(s) => Ok(s.jump_to_next_selection_point(&self.shared.dict)?),
                    _ => bail!("Editor is not in selecting state"),
                }
            } else {
                bail!("Editor is not in selecting state");
            }
        })
    }
    pub fn jump_to_prev_selection_point(&mut self) -> Result<(), EditorError> {
        expect_error("Unable to set selection poiont", || {
            let any = self.state.as_mut() as &mut dyn Any;
            if let Some(s) = any.downcast_mut::<Selecting>() {
                match &mut s.sel {
                    Selector::Phrase(s) => Ok(s.jump_to_prev_selection_point(&self.shared.dict)?),
                    _ => bail!("Editor is not in selecting state"),
                }
            } else {
                bail!("Editor is not in selecting state");
            }
        })
    }
    pub fn jump_to_first_selection_point(&mut self) -> Result<(), EditorError> {
        expect_error("Unable to set selection poiont", || {
            let any = self.state.as_mut() as &mut dyn Any;
            if let Some(s) = any.downcast_mut::<Selecting>() {
                match &mut s.sel {
                    Selector::Phrase(s) => {
                        s.jump_to_first_selection_point(&self.shared.dict);
                        Ok(())
                    }
                    _ => bail!("Editor is not in selecting state"),
                }
            } else {
                bail!("Editor is not in selecting state");
            }
        })
    }
    pub fn jump_to_last_selection_point(&mut self) -> Result<(), EditorError> {
        expect_error("Unable to set selection poiont", || {
            let any = self.state.as_mut() as &mut dyn Any;
            if let Some(s) = any.downcast_mut::<Selecting>() {
                match &mut s.sel {
                    Selector::Phrase(s) => {
                        s.jump_to_last_selection_point(&self.shared.dict);
                        Ok(())
                    }
                    _ => bail!("Editor is not in selecting state"),
                }
            } else {
                bail!("Editor is not in selecting state");
            }
        })
    }
    pub fn start_selecting(&mut self) -> Result<(), EditorError> {
        expect_error("Unable to start selecting", || {
            let any = self.state.as_mut() as &mut dyn Any;
            let transition = if let Some(s) = any.downcast_mut::<Entering>() {
                s.start_selecting(&mut self.shared)
            } else if let Some(s) = any.downcast_mut::<EnteringSyllable>() {
                // Force entering selection
                s.start_selecting(&mut self.shared)
            } else {
                Transition::Spin(EditorKeyBehavior::Bell)
            };
            match transition {
                Transition::ToState(to_state) => {
                    self.shared.last_key_behavior = EditorKeyBehavior::Absorb;
                    self.state = to_state;
                }
                Transition::RetryWith(_) => {
                    error!("Unexpected RetryWith transition from Selecting");
                    self.shared.last_key_behavior = EditorKeyBehavior::Bell;
                }
                Transition::Spin(behavior) => self.shared.last_key_behavior = behavior,
            }
            if self.is_selecting() {
                Ok(())
            } else {
                bail!("Current Editor state cannot transit to selecting");
            }
        })
    }
    pub fn notification(&self) -> &str {
        &self.shared.notice_buffer
    }
    pub fn flush(&self) {
        if let Some(ud) = self.shared.user_datadir.clone() {
            let mut file_options = File::options();
            file_options.create(true).write(true);

            #[cfg(target_family = "unix")]
            {
                use std::os::unix::fs::OpenOptionsExt;
                file_options.mode(0o600);
            }
            let mut hasher = RandomState::new().build_hasher();

            hasher.write("user_dict.csv".as_bytes());
            let user_dict_path = ud.join("user_dict.csv");
            let temp_path = ud.join(format!("{:x}.tmp", hasher.finish()));
            let temp_file = match file_options.open(&temp_path) {
                Ok(f) => f,
                Err(err) => {
                    error!("Unable to open file: {err}");
                    return;
                }
            };
            if let Err(err) = self
                .shared
                .dict
                .user_dict
                .to_writer(&self.shared.string_table, BufWriter::new(temp_file))
            {
                error!("Unable to write user dict file: {err}");
                let _ = fs::remove_file(&temp_path);
                return;
            };
            if let Err(err) = fs::rename(&temp_path, &user_dict_path) {
                error!("Unable to write user dict file: {err}");
                let _ = fs::remove_file(&temp_path);
                return;
            };

            hasher.write("history_dict.bin".as_bytes());
            let hist_dict_path = ud.join("history_dict.bin");
            let temp_path = ud.join(format!("{:x}.tmp", hasher.finish()));
            let temp_file = match file_options.open(&temp_path) {
                Ok(f) => f,
                Err(err) => {
                    error!("Unable to open file: {err}");
                    return;
                }
            };
            if let Err(err) = self
                .shared
                .dict
                .user_history
                .to_writer(&self.shared.string_table, BufWriter::new(temp_file))
            {
                error!("Unable to write user dict file: {err}");
                let _ = fs::remove_file(&temp_path);
                return;
            };
            if let Err(err) = fs::rename(&temp_path, &hist_dict_path) {
                error!("Unable to write user dict file: {err}");
                let _ = fs::remove_file(&temp_path);
                return;
            };
        }
    }
    pub fn set_keybindings(&mut self, keybindings: Vec<Keybinding>) {
        self.shared.keybindings = keybindings;
    }
    pub fn test_keybinding(&self, ev: KeyboardEvent) -> Option<Keybinding> {
        self.shared
            .keybindings
            .iter()
            .find(|kb| kb.matches(Prefix::Any, &ev))
            .cloned()
    }
}

impl SharedState {
    fn clear(&mut self) {
        self.last_key_behavior = EditorKeyBehavior::Absorb;
        self.com.clear();
        self.syl.clear();
        self.commit_buffer.clear();
        self.notice_buffer.clear();
        self.nth_conversion = 0;
    }
    fn conversion(&self) -> Vec<Interval> {
        let ctx = ConvertCtx {
            dict: &self.dict,
            string_table: &self.string_table,
        };
        let mut paths = self.conv.convert(ctx, self.com.as_ref());
        if paths.is_empty() {
            return vec![];
        }
        paths
            .swap_remove(self.nth_conversion % paths.len())
            .intervals
    }
    fn display(&self) -> String {
        self.conversion()
            .into_iter()
            .map(|interval| interval.text)
            .collect::<String>()
    }
    fn hypotheses(&self) -> Vec<Outcome> {
        let ctx = ConvertCtx {
            dict: &self.dict,
            string_table: &self.string_table,
        };
        self.conv.convert(ctx, self.com.as_ref())
    }
    fn snapshot_corrections(&mut self) {
        let outcome = self.hypotheses();
        if outcome.is_empty() {
            return;
        }
        let nth = self.nth_conversion % outcome.len();
        self.nth_conversion = 0;

        let first = &outcome[0].intervals;
        let final_ = &outcome[nth].intervals;

        let mut i = 0usize;
        for f in final_ {
            // advance to the first segment whose end is past f's start
            while i < first.len() && first[i].src.end <= f.src.start {
                i += 1;
            }

            let unchanged = i < first.len()
                && first[i].src.start == f.src.start
                && first[i].src.end == f.src.end
                && first[i].text == f.text;

            if unchanged || f.src.end <= f.src.start {
                continue;
            }

            let wid = self.string_table.intern(&f.text);
            self.com.select(Selection {
                start: f.src.start,
                end: f.src.end,
                wid,
                kind: SelectionKind::Manual,
            });
        }
        debug!("snapshot corrections: {:?}", &self.com);
    }
    fn snapshot(&mut self, flex: usize) {
        if !self.options.auto_snapshot_selections {
            return;
        }
        let mut should_skip = flex;
        for interval in self.conversion().into_iter().rev() {
            if should_skip > interval.len() {
                should_skip -= interval.len();
                continue;
            }
            let wid = self.string_table.intern(&interval.text);
            self.com.select(Selection {
                start: interval.src.start,
                end: interval.src.end,
                wid,
                kind: SelectionKind::Auto,
            });
        }
        self.nth_conversion = 0;
        debug!("snapshot current composition: {}", self.com);
    }
    fn src_cursor(&self) -> usize {
        self.com.cursor()
    }
    fn learn_phrase_in_range_notify(
        &mut self,
        start: usize,
        end: usize,
    ) -> Result<(), EditorError> {
        expect_error("Unable to learn phrase", || {
            let result = self.learn_phrase_in_range_quiet(start, end);
            match &result {
                Ok(phrase) => {
                    self.notice_buffer = format!("加入：{phrase}");
                    Ok(())
                }
                Err(msg) => {
                    msg.clone_into(&mut self.notice_buffer);
                    bail!("{}", msg)
                }
            }
        })
    }
    // FIXME enhance user visible reporting
    fn learn_phrase_in_range_quiet(&mut self, start: usize, end: usize) -> Result<String, String> {
        if end > self.com.len() {
            return Err("加詞失敗：字數不符或夾雜符號".to_owned());
        }
        let symbols = self.com.symbols()[start..end].to_vec();
        if symbols.iter().any(Symbol::is_char) {
            return Err("加詞失敗：字數不符或夾雜符號".to_owned());
        }
        let syllables: Vec<Syllable> = symbols
            .iter()
            .map(|s| s.to_syllable().unwrap_or_default())
            .collect();
        // FIXME
        let phrase = self
            .conversion()
            .into_iter()
            .map(|interval| interval.text)
            .collect::<String>()
            .as_bytes()
            .graphemes()
            .skip(start)
            .take(end - start)
            .collect::<String>();
        if self
            .dict
            .user_dict
            .lookup(&syllables, LookupStrategy::Standard)
            .into_iter()
            .any(|(wid, _)| self.string_table.get_text(wid).is_some_and(|s| s == phrase))
        {
            return Err(format!("已有：{phrase}"));
        }
        let result = self
            .learn_phrase(&syllables, &phrase)
            .map_err(|_| "加詞失敗：字數不符或夾雜符號".to_owned());
        // auto select the word after adding it
        self.com.select(Selection {
            start,
            end,
            wid: self.string_table.intern(&phrase),
            kind: SelectionKind::Manual,
        });
        if result.is_ok() {
            self.dirty_level += 1;
        }
        result.map(|_| phrase)
    }
    fn learn_phrase(&mut self, syllables: &[Syllable], phrase: &str) -> Result<(), EditorError> {
        expect_error("Failed to learn phrase", || {
            if syllables.len() != phrase.as_bytes().graphemes().count() {
                warn!(
                    "syllables({:?})[{}] and phrase({})[{}] has different length",
                    &syllables,
                    syllables.len(),
                    &phrase,
                    phrase.as_bytes().graphemes().count()
                );
            }
            let wid = self.string_table.intern(phrase);
            let phrases = self
                .dict
                .user_dict
                .lookup(syllables, LookupStrategy::Standard);
            if phrases.iter().any(|p| p.0 == wid) {
                return Ok(());
            }

            self.dict.user_dict.insert(syllables, wid);

            let new_gen = self.dict.user_history.new_gen();
            self.dict
                .user_history
                .observe_unigram(new_gen, syllables, wid);
            self.dict
                .user_history
                .observe_correction(WordId::BOS, WordId::EOS, syllables, wid);
            self.dirty_level += 1;
            Ok(())
        })
    }
    fn unlearn_phrase(&mut self, syllables: &[Syllable], phrase: &str) -> Result<(), EditorError> {
        let wid = self.string_table.intern(phrase);
        if syllables.len() == 1 {
            self.dict.user_dict.remove(syllables, wid);
        } else {
            self.dict.user_dict.ban(syllables, wid);
        }
        self.dict.user_history.remove(syllables, wid);
        self.dirty_level += 1;
        Ok(())
    }
    fn switch_language_mode(&mut self) {
        self.options = EditorOptions {
            language_mode: match self.options.language_mode {
                LanguageMode::English => LanguageMode::Chinese,
                LanguageMode::Chinese => LanguageMode::English,
            },
            ..self.options
        };
    }
    fn switch_character_form(&mut self) {
        self.options = EditorOptions {
            character_form: match self.options.character_form {
                CharacterForm::Halfwidth => CharacterForm::Fullwidth,
                CharacterForm::Fullwidth => CharacterForm::Halfwidth,
            },
            ..self.options
        };
    }
    fn cancel_selecting(&mut self) {
        self.com.pop_cursor();
    }
    fn insert_grapheme(&mut self, ch: impl ToString) {
        let g = ch.to_string();
        self.string_table.intern(&g);
        self.com.insert(Symbol::Grapheme(g));
    }
    /// Maps a character to the configured character form.
    fn to_character_form(&self, ch: char) -> char {
        match self.options.character_form {
            CharacterForm::Halfwidth => ch,
            CharacterForm::Fullwidth => full_width_symbol_input(ch),
        }
    }
    /// Handles a directly typed character: applies the character form, then
    /// auto-commits it when the composition buffer is empty, or inserts it.
    fn input_char(&mut self, ch: char) -> EditorKeyBehavior {
        let ch = self.to_character_form(ch);
        if self.com.is_empty() && self.options.auto_commit_symbols {
            self.commit_buffer.clear();
            self.commit_buffer.push(ch);
            EditorKeyBehavior::Commit
        } else {
            self.insert_grapheme(ch);
            EditorKeyBehavior::Absorb
        }
    }
    fn commit(&mut self) {
        self.commit_buffer.clear();
        if self.nth_conversion != 0 {
            self.snapshot_corrections();
        }
        let intervals = self.conversion();
        debug!("commit {}", self.com);
        if !self.options.disable_auto_learn_phrase && self.options.auto_learn_user_history {
            self.auto_learn(&intervals);
        }
        let output = intervals
            .into_iter()
            .map(|interval| interval.text)
            .collect::<String>();
        self.commit_buffer.push_str(&output);
        self.com.clear();
        self.last_key_behavior = EditorKeyBehavior::Commit;
    }
    fn try_auto_commit(&mut self) {
        let len = self.com.len();
        if len <= self.options.auto_commit_threshold {
            return;
        }

        let mut remove = 0;
        self.commit_buffer.clear();
        for it in self.conversion() {
            self.commit_buffer.push_str(&it.text);
            remove += it.len();
            if len - remove <= self.options.auto_commit_threshold {
                break;
            }
        }
        self.com.remove_front(remove);
        debug!(
            "buffer has {} symbols left after auto commit",
            self.com.len()
        );
        self.last_key_behavior = EditorKeyBehavior::Commit;
    }
    fn auto_learn(&mut self, intervals: &[Interval]) {
        let g = self.dict.user_history.new_gen();
        debug!("intervals {:?}", intervals);
        let selections = self.com.selections();
        let get_syllables = |range: Range<usize>| {
            if !self.com.symbols()[range.clone()]
                .iter()
                .all(|s| s.is_syllable())
            {
                return None;
            }
            // SAFETY: checked all are syllables above
            Some(
                self.com.symbols()[range]
                    .iter()
                    .map(|s| s.to_syllable().unwrap())
                    .collect::<Vec<_>>(),
            )
        };
        let mut iter = if self.options.auto_learn_new_words {
            collect_new_words(intervals, self.com.symbols())
        } else {
            collect_words(intervals)
        };
        iter.insert(0, (0..0, StringTable::WORD_BOS.to_owned()));
        iter.push((0..0, StringTable::WORD_EOS.to_owned()));
        for window in iter.windows(3) {
            let (_, left) = &window[0];
            let (range, word) = &window[1];
            let (_, right) = &window[2];
            let left_wid = self.string_table.intern(left);
            let right_wid = self.string_table.intern(right);
            let wid = self.string_table.intern(word);
            if let Some(syllables) = get_syllables(range.clone()) {
                debug!("autolearn unigram {:?} as {}", &syllables, &word);
                self.dict.user_history.observe_unigram(g, &syllables, wid);
                if selections.iter().any(|s| {
                    s.is_contained_by(range.start, range.end) && s.kind == SelectionKind::Manual
                }) {
                    debug!(
                        "record correction ({}, ({:?}, {}), {})",
                        left, syllables, &word, right
                    );
                    self.dict
                        .user_history
                        .observe_correction(left_wid, right_wid, &syllables, wid);
                }
            }
            debug!("autolearn bigram ({}, {})", left, word);
            self.dict.user_history.observe_bigram(g, left_wid, wid);
            self.dirty_level += 1;
        }
    }
}

fn collect_words(intervals: &[Interval]) -> Vec<(Range<usize>, String)> {
    let mut phrases = vec![];
    for interval in intervals {
        let pending = interval.text.clone().into_string();
        phrases.push((
            Range {
                start: interval.src.start,
                end: interval.src.end,
            },
            pending,
        ))
    }
    phrases
}

fn collect_new_words(intervals: &[Interval], symbols: &[Symbol]) -> Vec<(Range<usize>, String)> {
    let mut phrases = vec![];
    let mut collect = |range, pending| {
        if !phrases.iter().any(|(_, p)| p == &pending) {
            phrases.push((range, pending))
        }
    };
    let is_phrase =
        |it: &Interval| -> bool { symbols[it.src.to_range()].iter().all(|s| s.is_syllable()) };
    for part in
        intervals.chunk_by(|a, b| a.len() == 1 && b.len() == 1 && is_phrase(a) == is_phrase(b))
    {
        if part.len() == 1 {
            let interval = &part[0];
            let pending = interval.text.clone().into_string();
            collect(
                Range {
                    start: interval.src.start,
                    end: interval.src.end,
                },
                pending,
            );
        } else {
            // SAFETY: Check part len > 1
            let start = part[0].src.start;
            let end = part.last().unwrap().src.end;
            let pending = part.iter().map(|it| it.text.deref()).collect();
            collect(Range { start, end }, pending);
        }
    }
    phrases
}

impl Editor {
    /// Handles a KeyEvent
    pub fn process_keyevent(&mut self, key_event: KeyboardEvent) -> EditorKeyBehavior {
        info!("process {}", key_event);
        // reset?
        self.shared.notice_buffer.clear();
        if self.shared.last_key_behavior == EditorKeyBehavior::Commit {
            self.shared.commit_buffer.clear();
        }

        let orig_nth_conv = self.shared.nth_conversion;
        loop {
            match self.state.next(&mut self.shared, key_event) {
                Transition::ToState(to_state) => {
                    self.shared.last_key_behavior = EditorKeyBehavior::Absorb;
                    self.state = to_state;
                    break;
                }
                Transition::RetryWith(to_state) => {
                    self.state = to_state;
                }
                Transition::Spin(behavior) => {
                    self.shared.last_key_behavior = behavior;
                    break;
                }
            }
        }
        if self.shared.options.conversion_engine == ConversionEngineKind::SimpleEngine
            && self.is_entering()
            && !self.shared.com.is_empty()
        {
            self.shared.commit();
        }

        if self.is_entering() && self.shared.last_key_behavior == EditorKeyBehavior::Absorb {
            self.shared.try_auto_commit();
        }
        if self.shared.nth_conversion > 0 && self.shared.nth_conversion == orig_nth_conv {
            // Force snapshot if the user Tab multiple times and then
            // start typing or move the cursor
            self.shared.snapshot_corrections();
        } else if self.shared.nth_conversion == 0 {
            // Only try to auto snapshot if we didn't change the conversion candidate
            self.shared.snapshot(5);
        }
        debug!("last_key_behavior = {:?}", self.shared.last_key_behavior);
        debug!("comp: {:?}", &self.shared.com);
        const DIRTY_THRESHOLD: u16 = 0;
        if self.shared.dirty_level > DIRTY_THRESHOLD {
            let _ = self.flush();
            self.shared.dirty_level = 0;
        }
        self.shared.last_key_behavior
    }
}

#[derive(Debug)]
struct Entering;

#[derive(Debug)]
struct EnteringSyllable;

#[derive(Debug)]
struct Selecting {
    page_no: usize,
    action: SelectingAction,
    sel: Selector,
}

#[derive(Debug)]
struct QuickSelect {
    candidates: Vec<WordId>,
    begin: usize,
    end: usize,
    cycle: usize,
}

#[derive(Debug)]
enum SelectingAction {
    Insert,
    Replace,
}

#[derive(Debug)]
enum Selector {
    Phrase(PhraseSelector),
    Symbol(SymbolSelector),
    SpecialSymmbol(SpecialSymbolSelector),
}

#[derive(Debug)]
struct Highlighting {
    moving_cursor: usize,
}

impl Entering {
    fn start_selecting(&self, editor: &mut SharedState) -> Transition {
        match editor.com.symbol_for_select() {
            Some(symbol) => {
                if symbol.is_syllable() {
                    Transition::ToState(Box::new(Selecting::new_phrase(editor)))
                } else {
                    Transition::ToState(Box::new(Selecting::new_special_symbol(editor, symbol)))
                }
            }
            None => self.spin_ignore(),
        }
    }
    fn start_selecting_or_input_key(
        &self,
        editor: &mut SharedState,
        ev: KeyboardEvent,
    ) -> Transition {
        debug!("buffer {}", editor.com);
        match editor.com.symbol_for_select() {
            Some(symbol) => {
                if symbol.is_syllable() {
                    Transition::ToState(Box::new(Selecting::new_phrase(editor)))
                } else {
                    Transition::ToState(Box::new(Selecting::new_special_symbol(editor, symbol)))
                }
            }
            None => Transition::Spin(editor.input_char(ev.ksym.to_unicode())),
        }
    }
    fn start_quick_select_or_input_key(
        &self,
        editor: &mut SharedState,
        ev: KeyboardEvent,
    ) -> Transition {
        debug!("buffer {}", editor.com);
        match editor.com.symbol_for_select() {
            Some(symbol) => {
                if symbol.is_syllable() {
                    Transition::RetryWith(Box::new(QuickSelect::new(
                        editor,
                        editor.options.cycle_first_n_selects,
                    )))
                } else {
                    self.spin_bell()
                }
            }
            None => Transition::Spin(editor.input_char(ev.ksym.to_unicode())),
        }
    }
    fn start_symbol_input(&self, editor: &mut SharedState) -> Transition {
        if editor.sym_sel.is_empty() {
            self.spin_bell()
        } else {
            Transition::ToState(Box::new(Selecting::new_symbol(editor)))
        }
    }
    fn start_enter_syllable(&self) -> Transition {
        Transition::ToState(Box::new(EnteringSyllable))
    }
    fn start_highlighting(&self, start_cursor: usize) -> Transition {
        Transition::ToState(Box::new(Highlighting::new(start_cursor)))
    }
    fn spin_commit(&self) -> Transition {
        Transition::Spin(EditorKeyBehavior::Commit)
    }
}

impl State for Entering {
    fn next(&mut self, shared: &mut SharedState, ev: KeyboardEvent) -> Transition {
        let maybe_keybind = shared
            .keybindings
            .iter()
            .find(|kb| kb.matches(Prefix::Entering, &ev))
            .cloned();
        if let Some(keybind) = maybe_keybind {
            let handle = |shared: &mut SharedState| match keybind.action {
                Action::MoveCursorLeft => {
                    if shared.com.is_empty() {
                        return Some(self.spin_ignore());
                    }
                    shared
                        .com
                        .move_cursor_left(1, shared.options.auto_wrap_cursor);
                    Some(self.spin_absorb())
                }
                Action::MoveCursorRight => {
                    if shared.com.is_empty() {
                        return Some(self.spin_ignore());
                    }
                    shared
                        .com
                        .move_cursor_right(1, shared.options.auto_wrap_cursor);
                    Some(self.spin_absorb())
                }
                Action::QuickSelect => {
                    if !shared.options.space_is_select_key {
                        return None;
                    }
                    if shared.options.language_mode != LanguageMode::Chinese {
                        return None;
                    }
                    if shared.options.cycle_first_n_selects > 0 {
                        return Some(self.start_quick_select_or_input_key(shared, ev));
                    }
                    return Some(self.start_selecting_or_input_key(shared, ev));
                }
                Action::Ignore => Some(self.spin_ignore()),
                Action::Other(_) => Some(self.spin_ignore()),
            };
            if let Some(transition) = handle(shared) {
                return transition;
            }
        }
        match ev.ksym {
            SYM_BACKSPACE => {
                if shared.com.is_empty() {
                    self.spin_ignore()
                } else {
                    shared.com.remove_before_cursor();
                    self.spin_absorb()
                }
            }
            SYM_CAPSLOCK => {
                shared.switch_language_mode();
                self.spin_absorb()
            }
            code if ev.ksym.is_digit() && ev.is_state_on(KeyState::Control) => {
                let n = code.to_digit().unwrap_or_default() as usize;
                if n == 0 || n == 1 {
                    return self.start_symbol_input(shared);
                }
                let result = match shared.options.user_phrase_add_dir {
                    UserPhraseAddDirection::Forward => shared
                        .learn_phrase_in_range_notify(shared.src_cursor(), shared.src_cursor() + n),
                    UserPhraseAddDirection::Backward => {
                        if shared.src_cursor() >= n {
                            shared.learn_phrase_in_range_notify(
                                shared.src_cursor() - n,
                                shared.src_cursor(),
                            )
                        } else {
                            "加詞失敗：字數不符或夾雜符號".clone_into(&mut shared.notice_buffer);
                            return self.spin_bell();
                        }
                    }
                };
                match result {
                    Ok(_) => self.spin_absorb(),
                    Err(_) => self.spin_bell(),
                }
            }
            SYM_RETURN | SYM_ESC | SYM_TAB | SYM_HOME | SYM_END | SYM_LEFT | SYM_RIGHT | SYM_UP
            | SYM_DOWN | SYM_PAGEUP | SYM_PAGEDOWN
                if shared.com.is_empty() =>
            {
                self.spin_ignore()
            }
            SYM_TAB if shared.com.is_end_of_buffer() => {
                shared.nth_conversion += 1;
                self.spin_absorb()
            }
            SYM_TAB => {
                let interval_ends: Vec<_> = shared.conversion().iter().map(|it| it.end).collect();
                if interval_ends.contains(&shared.src_cursor()) {
                    shared.com.insert_glue();
                } else {
                    shared.com.insert_break();
                }
                self.spin_absorb()
            }
            // DoubleTab => {
            //     // editor.reset_user_break_and_connect_at_cursor();
            //     (EditorKeyBehavior::Absorb, &Entering)
            // }
            SYM_DELETE => {
                if shared.com.is_end_of_buffer() {
                    self.spin_ignore()
                } else {
                    shared.com.remove_after_cursor();
                    self.spin_absorb()
                }
            }
            SYM_HOME => {
                // shared.snapshot();
                shared.com.move_cursor_to_beginning();
                self.spin_absorb()
            }
            SYM_LEFT if ev.is_state_on(KeyState::Shift) => {
                if shared.com.is_beginning_of_buffer() {
                    return self.spin_ignore();
                }
                // shared.snapshot();
                self.start_highlighting(shared.src_cursor() - 1)
            }
            SYM_RIGHT if ev.is_state_on(KeyState::Shift) => {
                if shared.com.is_end_of_buffer() {
                    return self.spin_ignore();
                }
                // shared.snapshot();
                self.start_highlighting(shared.src_cursor() + 1)
            }
            SYM_UP => self.spin_ignore(),
            SYM_SPACE
                if ev.is_state_on(KeyState::Shift)
                    && shared.options.enable_fullwidth_toggle_key =>
            {
                shared.switch_character_form();
                self.spin_absorb()
            }
            SYM_DOWN => {
                debug!("buffer {}", shared.com);
                self.start_selecting(shared)
            }
            SYM_END | SYM_PAGEUP | SYM_PAGEDOWN => {
                // shared.snapshot();
                shared.com.move_cursor_to_end();
                self.spin_absorb()
            }
            SYM_RETURN => {
                shared.commit();
                self.spin_commit()
            }
            SYM_ESC => {
                if shared.options.esc_clear_all_buffer && !shared.com.is_empty() {
                    shared.com.clear();
                    self.spin_absorb()
                } else {
                    self.spin_ignore()
                }
            }
            _ if ev.ksym.is_keypad() && ev.is_state_on(KeyState::NumLock) => {
                Transition::Spin(shared.input_char(ev.ksym.to_unicode()))
            }
            _ => {
                if shared.nth_conversion != 0 {
                    shared.snapshot_corrections();
                }
                match shared.options.language_mode {
                    LanguageMode::Chinese if ev.ksym == SYM_GRAVE && !ev.has_modifiers() => {
                        self.start_symbol_input(shared)
                    }
                    LanguageMode::Chinese if ev.ksym == SYM_SPACE => {
                        Transition::Spin(shared.input_char(ev.ksym.to_unicode()))
                    }
                    LanguageMode::Chinese => {
                        if shared.options.easy_symbol_input && ev.is_state_on(KeyState::Shift) {
                            // Priortize symbol input
                            if let Some(expended) =
                                shared.abbr.find_abbrev(ev.ksym.to_unicode()).cloned()
                            {
                                for ch in expended.as_bytes().graphemes() {
                                    shared.insert_grapheme(ch);
                                }
                                shared.snapshot(0);
                                return self.spin_absorb();
                            }
                        }
                        if !ev.has_modifiers() && KeyBehavior::Absorb == shared.syl.key_press(ev) {
                            return self.start_enter_syllable();
                        }
                        if shared.options.auto_fullwidth_symbols {
                            if let Some(sym) = special_symbol_input(ev.ksym.to_unicode()) {
                                shared.insert_grapheme(sym);
                                shared.snapshot(0);
                                return self.spin_absorb();
                            }
                        }
                        if ev.ksym.is_unicode() {
                            return Transition::Spin(shared.input_char(ev.ksym.to_unicode()));
                        }
                        self.spin_bell()
                    }
                    LanguageMode::English => {
                        if !ev.ksym.is_unicode() {
                            return self.spin_bell();
                        }
                        Transition::Spin(shared.input_char(ev.ksym.to_unicode()))
                    }
                }
            }
        }
    }
}

impl EnteringSyllable {
    fn start_entering(&self) -> Transition {
        Transition::ToState(Box::new(Entering))
    }
    fn start_selecting(&self, editor: &mut SharedState) -> Transition {
        editor.syl.clear();
        match editor.com.symbol_for_select() {
            Some(symbol) => {
                if symbol.is_syllable() {
                    Transition::ToState(Box::new(Selecting::new_phrase(editor)))
                } else {
                    Transition::ToState(Box::new(Selecting::new_special_symbol(editor, symbol)))
                }
            }
            None => self.spin_ignore(),
        }
    }
    fn start_selecting_simple_engine(&self, editor: &mut SharedState) -> Transition {
        editor.syl.clear();
        Transition::ToState(Box::new(Selecting::new_phrase_for_simple_engine(editor)))
    }
}

impl State for EnteringSyllable {
    fn next(&mut self, shared: &mut SharedState, ev: KeyboardEvent) -> Transition {
        match ev.ksym {
            SYM_BACKSPACE => {
                shared.syl.remove_last();

                if !shared.syl.is_empty() {
                    self.spin_absorb()
                } else {
                    self.start_entering()
                }
            }
            SYM_CAPSLOCK => {
                shared.syl.clear();
                shared.switch_language_mode();
                self.start_entering()
            }
            SYM_ESC => {
                shared.syl.clear();
                if shared.options.esc_clear_all_buffer {
                    shared.com.clear();
                }
                self.start_entering()
            }
            SYM_RETURN => {
                for ch in shared.syl.read().to_string().chars() {
                    shared.insert_grapheme(ch);
                }
                shared.syl.clear();
                self.start_entering()
            }
            _ => {
                let lookup_strategy = match shared.options.conversion_engine {
                    ConversionEngineKind::ChewingEngine | ConversionEngineKind::SimpleEngine => {
                        LookupStrategy::Standard
                    }
                    ConversionEngineKind::FuzzyChewingEngine => LookupStrategy::FuzzyPartialPrefix,
                };
                let key_behavior = match lookup_strategy {
                    LookupStrategy::FuzzyPartialPrefix => shared.syl.fuzzy_key_press(ev),
                    LookupStrategy::Standard => shared.syl.key_press(ev),
                };
                match key_behavior {
                    KeyBehavior::Absorb => self.spin_absorb(),
                    KeyBehavior::Fuzzy(syl) => {
                        if !shared.dict.lookup(&[syl], lookup_strategy).is_empty() {
                            shared.com.insert(Symbol::from(syl));
                        }
                        self.spin_absorb()
                    }
                    KeyBehavior::Commit => {
                        if !shared
                            .dict
                            .lookup(&[shared.syl.read()], lookup_strategy)
                            .is_empty()
                        {
                            shared.com.insert(Symbol::from(shared.syl.read()));
                            shared.syl.clear();
                            if shared.options.conversion_engine
                                == ConversionEngineKind::SimpleEngine
                            {
                                self.start_selecting_simple_engine(shared)
                            } else {
                                self.start_entering()
                            }
                        } else {
                            if shared.options.keep_invalid_zhuyin {
                                self.spin_bell()
                            } else {
                                shared.syl.clear();
                                self.start_entering()
                            }
                        }
                    }
                    _ => self.spin_bell(),
                }
            }
        }
    }
}

impl Selecting {
    fn new_phrase(editor: &mut SharedState) -> Self {
        editor.com.push_cursor();
        editor.com.clamp_cursor();

        let mut sel = PhraseSelector::new(
            !editor.options.phrase_choice_rearward,
            editor.options.conversion_engine,
            editor.com.to_composition(),
        );
        sel.init(editor.src_cursor(), &editor.dict);

        Selecting {
            page_no: 0,
            action: SelectingAction::Replace,
            sel: Selector::Phrase(sel),
        }
    }
    fn new_phrase_for_simple_engine(editor: &mut SharedState) -> Self {
        editor.com.push_cursor();
        // editor.com.clamp_cursor();

        let mut sel = PhraseSelector::new(
            false,
            editor.options.conversion_engine,
            editor.com.to_composition(),
        );
        sel.init_single_word(editor.src_cursor());

        Selecting {
            page_no: 0,
            action: SelectingAction::Replace,
            sel: Selector::Phrase(sel),
        }
    }
    fn new_symbol(editor: &mut SharedState) -> Self {
        Selecting {
            page_no: 0,
            action: SelectingAction::Insert,
            sel: Selector::Symbol(editor.sym_sel.clone()),
        }
    }
    fn new_special_symbol(editor: &mut SharedState, symbol: Symbol) -> Self {
        editor.com.push_cursor();
        editor.com.clamp_cursor();

        let sel = SpecialSymbolSelector::new(symbol);
        if sel.menu().is_empty() {
            // If there's no special symbol then fallback to dynamic symbol table
            let mut sel = Self::new_symbol(editor);
            sel.action = SelectingAction::Replace;
            sel
        } else {
            Selecting {
                page_no: 0,
                action: SelectingAction::Replace,
                sel: Selector::SpecialSymmbol(sel),
            }
        }
    }
    fn candidates(&self, editor: &SharedState) -> Vec<String> {
        let res = match &self.sel {
            Selector::Phrase(sel) => sel
                .candidates(editor)
                .into_iter()
                .filter_map(|wid| editor.string_table.get_text(wid))
                .map(|s| s.into())
                .collect(),
            Selector::Symbol(sel) => sel.menu(),
            Selector::SpecialSymmbol(sel) => sel.menu(),
        };
        debug!("show candidates: {res:?}");
        res
    }
    fn total_page(&self, editor: &SharedState) -> usize {
        self.candidates(editor)
            .len()
            .div_ceil(editor.options.candidates_per_page)
    }
    fn select(&mut self, editor: &mut SharedState, n: usize) -> Transition {
        let offset = self.page_no * editor.options.candidates_per_page + n;
        match self.sel {
            Selector::Phrase(ref sel) => {
                let candidates = sel.candidates(editor);
                match candidates.get(offset) {
                    Some(wid) => {
                        if let Some(interval) = editor
                            .conversion()
                            .iter()
                            .find(|it| it.contains_range(sel.begin(), sel.end()))
                        {
                            for (i, ch) in interval.text.as_bytes().graphemes().enumerate() {
                                let wid = editor.string_table.intern(ch);
                                editor.com.select(Selection {
                                    start: interval.src.start + i,
                                    end: interval.src.start + i + 1,
                                    wid,
                                    kind: SelectionKind::Auto,
                                });
                            }
                        }
                        let selection = Selection {
                            start: sel.begin(),
                            end: sel.end(),
                            wid: *wid,
                            kind: SelectionKind::Manual,
                        };
                        let len = selection.len();
                        editor.com.select(selection);
                        debug!("Auto Shift {}", editor.options.auto_shift_cursor);
                        editor.com.pop_cursor();
                        if editor.options.auto_shift_cursor {
                            if editor.options.phrase_choice_rearward {
                                editor.com.move_cursor_right(1, false);
                            } else {
                                editor.com.move_cursor_right(len, false);
                            }
                        }
                        self.start_entering()
                    }
                    None => self.spin_bell(),
                }
            }
            Selector::Symbol(ref mut sel) => match sel.select(offset) {
                Some(s) => {
                    editor.string_table.intern(&s);
                    let sym = Symbol::Grapheme(s);
                    match self.action {
                        SelectingAction::Insert => editor.com.insert(sym),
                        SelectingAction::Replace => editor.com.replace(sym),
                    }
                    editor.com.pop_cursor();
                    self.start_entering()
                }
                None => {
                    self.page_no = 0;
                    self.spin_absorb()
                }
            },
            Selector::SpecialSymmbol(ref sel) => match sel.select(offset) {
                Some(s) => {
                    editor.string_table.intern(&s);
                    let sym = Symbol::Grapheme(s);
                    match self.action {
                        SelectingAction::Insert => editor.com.insert(sym),
                        SelectingAction::Replace => editor.com.replace(sym),
                    }
                    editor.com.pop_cursor();
                    self.start_entering()
                }
                None => {
                    self.page_no = 0;
                    self.spin_absorb()
                }
            },
        }
    }
    fn start_entering(&self) -> Transition {
        Transition::ToState(Box::new(Entering))
    }
}

impl State for Selecting {
    fn next(&mut self, shared: &mut SharedState, ev: KeyboardEvent) -> Transition {
        if ev.is_state_on(KeyState::Control) || ev.is_state_on(KeyState::Shift) {
            return self.spin_bell();
        }

        match ev.ksym {
            SYM_BACKSPACE => {
                shared.cancel_selecting();
                self.start_entering()
            }
            SYM_CAPSLOCK => {
                shared.switch_language_mode();
                shared.cancel_selecting();
                self.start_entering()
            }
            SYM_UP => {
                shared.cancel_selecting();
                self.start_entering()
            }
            SYM_DOWN | SYM_SPACE => {
                if self.page_no + 1 < self.total_page(shared) {
                    self.page_no += 1;
                } else {
                    self.page_no = 0;
                    match &mut self.sel {
                        Selector::Phrase(sel) => {
                            sel.next(&shared.dict);
                        }
                        Selector::Symbol(_sel) => (),
                        Selector::SpecialSymmbol(_sel) => (),
                    }
                }
                self.spin_absorb()
            }
            SYM_LOWER_J
                if shared.options.conversion_engine != ConversionEngineKind::SimpleEngine =>
            {
                if shared.com.is_empty() {
                    return self.spin_ignore();
                }
                let begin = match &self.sel {
                    Selector::Phrase(sel) => sel.begin(),
                    Selector::Symbol(_) => shared.com.cursor(),
                    Selector::SpecialSymmbol(_) => shared.com.cursor(),
                };
                shared.com.move_cursor(begin.saturating_sub(1));
                let sym = shared.com.symbol().expect("should have symbol");
                if sym.is_syllable() {
                    let mut sel = PhraseSelector::new(
                        !shared.options.phrase_choice_rearward,
                        shared.options.conversion_engine,
                        shared.com.to_composition(),
                    );
                    sel.init(shared.src_cursor(), &shared.dict);
                    self.sel = Selector::Phrase(sel);
                } else {
                    let sel = SpecialSymbolSelector::new(sym);
                    self.sel = Selector::SpecialSymmbol(sel);
                }
                self.spin_absorb()
            }
            SYM_LOWER_K
                if shared.options.conversion_engine != ConversionEngineKind::SimpleEngine =>
            {
                if shared.com.is_empty() {
                    return self.spin_ignore();
                }
                let begin = match &self.sel {
                    Selector::Phrase(sel) => sel.begin(),
                    Selector::Symbol(_) => shared.com.cursor(),
                    Selector::SpecialSymmbol(_) => shared.com.cursor(),
                };
                shared.com.move_cursor(begin.saturating_add(1));
                shared.com.clamp_cursor();
                let sym = shared.com.symbol().expect("should have symbol");
                if sym.is_syllable() {
                    let mut sel = PhraseSelector::new(
                        !shared.options.phrase_choice_rearward,
                        shared.options.conversion_engine,
                        shared.com.to_composition(),
                    );
                    sel.init(shared.src_cursor(), &shared.dict);
                    self.sel = Selector::Phrase(sel);
                } else {
                    let sel = SpecialSymbolSelector::new(sym);
                    self.sel = Selector::SpecialSymmbol(sel);
                }
                self.spin_absorb()
            }
            SYM_LEFT | SYM_PAGEUP => {
                if self.page_no > 0 {
                    self.page_no -= 1;
                } else {
                    self.page_no = self.total_page(shared).saturating_sub(1);
                }
                self.spin_absorb()
            }
            SYM_RIGHT | SYM_PAGEDOWN => {
                if self.page_no + 1 < self.total_page(shared) {
                    self.page_no += 1;
                } else {
                    self.page_no = 0;
                }
                self.spin_absorb()
            }
            _ if ev.ksym.is_digit() => {
                let n = ev.ksym.to_digit().unwrap() as usize;
                let n = if n == 0 { 9 } else { n - 1 };
                self.select(shared, n)
            }
            SYM_ESC => {
                shared.cancel_selecting();
                shared.com.pop_cursor();
                if shared.options.conversion_engine == ConversionEngineKind::SimpleEngine {
                    shared.com.clear();
                }
                self.start_entering()
            }
            SYM_DELETE => {
                // NB: should be Ignore but return Absorb for backward compat
                self.spin_absorb()
            }
            _ => {
                if shared.options.conversion_engine == ConversionEngineKind::SimpleEngine {
                    return Transition::RetryWith(Box::new(EnteringSyllable));
                }
                self.spin_bell()
            }
        }
    }
}

impl QuickSelect {
    fn new(editor: &mut SharedState, max_cycle: usize) -> Self {
        editor.com.push_cursor();
        editor.com.clamp_cursor();

        let mut sel = PhraseSelector::new(
            !editor.options.phrase_choice_rearward,
            editor.options.conversion_engine,
            editor.com.to_composition(),
        );
        sel.init(editor.src_cursor(), &editor.dict);

        let mut skip_count = 0;
        loop {
            let begin = sel.begin();
            let end = sel.end();

            // Find the word id of current range
            // XXX: indexing the display buffer with symbol offset is not accurate.
            let display = editor
                .display()
                .as_bytes()
                .graphemes()
                .skip(begin)
                .take(end - begin)
                .collect::<String>();
            let wid = editor.string_table.intern(&display);

            // Finalize the candidates
            let candidates = sel
                .candidates(editor)
                .into_iter()
                .filter(|&cand| cand != wid)
                .take(max_cycle)
                .collect::<Vec<_>>();
            if candidates.is_empty() && skip_count < 11 {
                sel.next(&editor.dict);
                skip_count += 1;
                continue;
            }

            return QuickSelect {
                candidates,
                cycle: 0,
                begin,
                end,
            };
        }
    }
    fn start_selecting(&self, editor: &mut SharedState) -> Transition {
        Transition::ToState(Box::new(Selecting::new_phrase(editor)))
    }
    fn retry_with_entering(&self) -> Transition {
        Transition::RetryWith(Box::new(Entering))
    }
    fn handle(
        &mut self,
        editor: &mut SharedState,
        _ev: KeyboardEvent,
        action: Action,
    ) -> Transition {
        match action {
            Action::QuickSelect => {
                if self.cycle > self.candidates.len() {
                    editor.com.pop_cursor();
                    return self.start_selecting(editor);
                }
                match self.candidates.get(self.cycle) {
                    Some(wid) => {
                        if let Some(interval) = editor
                            .conversion()
                            .iter()
                            .find(|it| it.contains_range(self.begin, self.end))
                        {
                            for (i, ch) in interval.text.as_bytes().graphemes().enumerate() {
                                let wid = editor.string_table.intern(ch);
                                editor.com.select(Selection {
                                    start: interval.start + i,
                                    end: interval.start + i + 1,
                                    wid,
                                    kind: SelectionKind::Auto,
                                });
                            }
                        }
                        let selection = Selection {
                            start: self.begin,
                            end: self.end,
                            wid: *wid,
                            kind: SelectionKind::Manual,
                        };
                        editor.com.select(selection);
                        editor.com.pop_cursor();
                        self.cycle += 1;
                        return self.spin_absorb();
                    }
                    None => self.start_selecting(editor),
                }
            }
            _ => self.retry_with_entering(),
        }
    }
}

impl State for QuickSelect {
    fn next(&mut self, shared: &mut SharedState, ev: KeyboardEvent) -> Transition {
        let maybe_keybind = shared
            .keybindings
            .iter()
            .find(|kb| kb.matches(Prefix::Entering, &ev))
            .cloned();
        if let Some(keybind) = maybe_keybind {
            return self.handle(shared, ev, keybind.action);
        }
        self.retry_with_entering()
    }
}

impl Highlighting {
    fn new(moving_cursor: usize) -> Self {
        Highlighting { moving_cursor }
    }
    fn start_entering(&self) -> Transition {
        Transition::ToState(Box::new(Entering))
    }
}

impl State for Highlighting {
    fn next(&mut self, shared: &mut SharedState, ev: KeyboardEvent) -> Transition {
        match ev.ksym {
            SYM_CAPSLOCK => {
                shared.switch_language_mode();
                self.start_entering()
            }
            SYM_LEFT if ev.is_state_on(KeyState::Shift) => {
                if self.moving_cursor != 0 {
                    self.moving_cursor -= 1;
                }
                self.spin_absorb()
            }
            SYM_RIGHT if ev.is_state_on(KeyState::Shift) => {
                if self.moving_cursor != shared.com.len() {
                    self.moving_cursor += 1;
                }
                self.spin_absorb()
            }
            SYM_RETURN => {
                let start = min(self.moving_cursor, shared.com.cursor());
                let end = max(self.moving_cursor, shared.com.cursor());
                shared.com.move_cursor(self.moving_cursor);
                let _ = shared.learn_phrase_in_range_notify(start, end);
                self.start_entering()
            }
            _ => self.start_entering(),
        }
    }
}

#[derive(Debug)]
pub struct EditorBuilder {
    string_table: StringTable,
    static_dict: StaticDict,
    user_dict: UserDict,
    history_dict: UserHistory,
    lm: StaticLm,
    abbrev: AbbrevTable,
    sym_sel: SymbolSelector,
    lookup_strategy: LookupStrategy,
}

impl EditorBuilder {
    pub fn new() -> Self {
        let string_table = StringTable::new();
        let user_dict = UserDict::new();
        let history_dict = UserHistory::new();

        Self {
            string_table,
            static_dict: StaticDict::new(),
            user_dict,
            history_dict,
            lm: StaticLm::new(),
            abbrev: AbbrevTable::new(),
            sym_sel: SymbolSelector::default(),
            lookup_strategy: LookupStrategy::Standard,
        }
    }

    pub fn string_table(mut self, st: StringTable) -> Self {
        self.string_table = st;
        self
    }

    pub fn static_dict(mut self, d: StaticDict) -> Self {
        self.static_dict = d;
        self
    }

    pub fn user_dict(mut self, d: UserDict) -> Self {
        self.user_dict = d;
        self
    }

    pub fn history_dict(mut self, d: UserHistory) -> Self {
        self.history_dict = d;
        self
    }

    pub fn static_lm(mut self, lm: StaticLm) -> Self {
        self.lm = lm;
        self
    }

    pub fn lookup_strategy(mut self, s: LookupStrategy) -> Self {
        self.lookup_strategy = s;
        self
    }

    pub fn symbol_selector(mut self, sym_sel: SymbolSelector) -> Self {
        self.sym_sel = sym_sel;
        self
    }

    pub fn build(self) -> Editor {
        let dict = CompositeDict::new(self.static_dict.clone(), self.history_dict, self.user_dict);

        let word_lattice_builder = LatticeBuilder {
            strategy: self.lookup_strategy,
        };

        let decoder = Decoder {
            lm: self.lm,
            lambda: Decoder::LAMBDA,
        };

        let mut rule_filter = RuleFilter::new();
        rule_filter.enable();

        let conversion_engine = Box::new(ChewingEngine {
            word_lattice_builder,
            decoder: decoder.clone(),
            rule_filter,
        });

        Editor::new(
            None,
            conversion_engine,
            self.string_table,
            dict,
            decoder,
            self.abbrev,
            self.sym_sel,
        )
    }
}

impl_context_error!(pub EditorError);
impl_context_error!(pub NewEditorError);

#[cfg(test)]
mod tests {
    use super::collect_new_words;
    use crate::conversion::Span;
    use crate::dictionary::LookupStrategy;
    use crate::dictionary::StringTable;
    use crate::dictionary::StringTableBuilder;
    use crate::dictionary::WordVariant;
    use crate::editor::SymbolSelector;
    use crate::editor::collect_words;
    use crate::editor::{EditorBuilder, LanguageMode};
    use crate::lm::StaticDictBuilder;
    use crate::lm::StaticDictEntry;
    use crate::user::UserDict;
    use crate::{
        conversion::{Interval, Symbol},
        editor::EditorKeyBehavior,
        input::{
            KeyboardEvent, keycode,
            keymap::{QWERTY_MAP, map_ascii},
            keysym,
        },
        syl,
        zhuyin::Bopomofo as bpmf,
    };

    const CAPSLOCK_EVENT: KeyboardEvent = KeyboardEvent::builder()
        .code(keycode::KEY_CAPSLOCK)
        .ksym(keysym::SYM_CAPSLOCK)
        .caps_lock_if(true)
        .build();

    #[test]
    fn editing_mode_input_bopomofo() {
        let mut editor = EditorBuilder::new().build();

        let ev = KeyboardEvent {
            code: keycode::KEY_H,
            ksym: keysym::SYM_LOWER_H,
            state: 0,
        };
        let key_behavior = editor.process_keyevent(ev);

        assert_eq!(EditorKeyBehavior::Absorb, key_behavior);
        assert_eq!(syl![bpmf::C], editor.syllable_buffer());

        let ev = KeyboardEvent {
            code: keycode::KEY_K,
            ksym: keysym::SYM_LOWER_K,
            state: 0,
        };
        let key_behavior = editor.process_keyevent(ev);

        assert_eq!(EditorKeyBehavior::Absorb, key_behavior);
        assert_eq!(syl![bpmf::C, bpmf::E], editor.syllable_buffer());
    }

    #[test]
    fn editing_mode_input_bopomofo_commit() {
        let mut builder = StringTableBuilder::new();
        builder.insert("冊");
        let string_table = builder.build();
        let mut dict_builder = StaticDictBuilder::new();
        dict_builder.insert(
            &[syl![bpmf::C, bpmf::E, bpmf::TONE4]],
            StaticDictEntry {
                wid: string_table.get_wid("冊").unwrap(),
                variant: WordVariant::Primary,
            },
        );
        let dict = dict_builder.build();
        let mut editor = EditorBuilder::new()
            .string_table(string_table)
            .static_dict(dict)
            .build();

        let keys = [b'h', b'k', b'4'];
        let key_behaviors: Vec<_> = keys
            .into_iter()
            .map(|key| map_ascii(&QWERTY_MAP, key))
            .map(|ev| editor.process_keyevent(ev))
            .collect();

        assert_eq!(
            vec![
                EditorKeyBehavior::Absorb,
                EditorKeyBehavior::Absorb,
                EditorKeyBehavior::Absorb
            ],
            key_behaviors
        );
        assert!(editor.syllable_buffer().is_empty());
        assert_eq!("冊", editor.display());
    }

    #[test]
    fn editing_mode_input_bopomofo_select() {
        let mut builder = StringTableBuilder::new();
        builder.insert("冊");
        builder.insert("測");
        let mut string_table = builder.build();
        let mut dict_builder = StaticDictBuilder::new();
        dict_builder.insert(
            &[syl![bpmf::C, bpmf::E, bpmf::TONE4]],
            StaticDictEntry {
                wid: string_table.get_wid("冊").unwrap(),
                variant: WordVariant::Primary,
            },
        );
        dict_builder.insert(
            &[syl![bpmf::C, bpmf::E, bpmf::TONE4]],
            StaticDictEntry {
                wid: string_table.get_wid("測").unwrap(),
                variant: WordVariant::Primary,
            },
        );
        let dict = dict_builder.build();
        let mut user_dict = UserDict::new();
        user_dict.boost(
            &[syl![bpmf::C, bpmf::E, bpmf::TONE4]],
            string_table.intern("測"),
        );
        let mut editor = EditorBuilder::new()
            .string_table(string_table)
            .static_dict(dict)
            .user_dict(user_dict)
            .build();

        editor.set_editor_options(|opt| opt.sort_candidates_by_frequency = false);

        editor.process_keyevent(
            KeyboardEvent::builder()
                .code(keycode::KEY_H)
                .ksym(keysym::SYM_LOWER_H)
                .build(),
        );
        editor.process_keyevent(
            KeyboardEvent::builder()
                .code(keycode::KEY_K)
                .ksym(keysym::SYM_LOWER_H)
                .build(),
        );
        editor.process_keyevent(
            KeyboardEvent::builder()
                .code(keycode::KEY_4)
                .ksym(keysym::SYM_4)
                .build(),
        );
        editor.process_keyevent(
            KeyboardEvent::builder()
                .code(keycode::KEY_DOWN)
                .ksym(keysym::SYM_DOWN)
                .build(),
        );
        let candidates = editor
            .all_candidates()
            .expect("should be in selection mode");
        assert_eq!(vec!["冊", "測"], candidates);
    }

    #[test]
    fn editing_mode_input_bopomofo_select_sorted() {
        let mut builder = StringTableBuilder::new();
        builder.insert("冊");
        builder.insert("測");
        let mut string_table = builder.build();
        let mut dict_builder = StaticDictBuilder::new();
        dict_builder.insert(
            &[syl![bpmf::C, bpmf::E, bpmf::TONE4]],
            StaticDictEntry {
                wid: string_table.get_wid("冊").unwrap(),
                variant: WordVariant::Primary,
            },
        );
        dict_builder.insert(
            &[syl![bpmf::C, bpmf::E, bpmf::TONE4]],
            StaticDictEntry {
                wid: string_table.get_wid("測").unwrap(),
                variant: WordVariant::Primary,
            },
        );
        let dict = dict_builder.build();
        let mut user_dict = UserDict::new();
        user_dict.boost(
            &[syl![bpmf::C, bpmf::E, bpmf::TONE4]],
            string_table.intern("測"),
        );
        user_dict.boost(
            &[syl![bpmf::C, bpmf::E, bpmf::TONE4]],
            string_table.intern("測"),
        );
        let mut editor = EditorBuilder::new()
            .string_table(string_table)
            .static_dict(dict)
            .user_dict(user_dict)
            .build();

        editor.set_editor_options(|opt| opt.sort_candidates_by_frequency = true);

        editor.process_keyevent(
            KeyboardEvent::builder()
                .code(keycode::KEY_H)
                .ksym(keysym::SYM_LOWER_H)
                .build(),
        );
        editor.process_keyevent(
            KeyboardEvent::builder()
                .code(keycode::KEY_K)
                .ksym(keysym::SYM_LOWER_H)
                .build(),
        );
        editor.process_keyevent(
            KeyboardEvent::builder()
                .code(keycode::KEY_4)
                .ksym(keysym::SYM_4)
                .build(),
        );
        editor.process_keyevent(
            KeyboardEvent::builder()
                .code(keycode::KEY_DOWN)
                .ksym(keysym::SYM_DOWN)
                .build(),
        );
        let candidates = editor
            .all_candidates()
            .expect("should be in selection mode");
        assert_eq!(vec!["測", "冊"], candidates);
    }

    #[test]
    fn editing_mode_input_chinese_to_english_mode() {
        let mut builder = StringTableBuilder::new();
        builder.insert("冊");
        builder.insert("測");
        let string_table = builder.build();
        let mut dict_builder = StaticDictBuilder::new();
        dict_builder.insert(
            &[syl![bpmf::C, bpmf::E, bpmf::TONE4]],
            StaticDictEntry {
                wid: string_table.get_wid("冊").unwrap(),
                variant: WordVariant::Primary,
            },
        );
        let dict = dict_builder.build();
        let mut editor = EditorBuilder::new()
            .string_table(string_table)
            .static_dict(dict)
            .build();

        let keys = [
            map_ascii(&QWERTY_MAP, b'h'),
            map_ascii(&QWERTY_MAP, b'k'),
            map_ascii(&QWERTY_MAP, b'4'),
            // Toggle english mode
            CAPSLOCK_EVENT,
            map_ascii(&QWERTY_MAP, b'z'),
        ];

        let key_behaviors: Vec<_> = keys
            .iter()
            .map(|&key| editor.process_keyevent(key))
            .collect();

        assert_eq!(
            vec![
                EditorKeyBehavior::Absorb,
                EditorKeyBehavior::Absorb,
                EditorKeyBehavior::Absorb,
                EditorKeyBehavior::Absorb,
                EditorKeyBehavior::Absorb,
            ],
            key_behaviors
        );
        assert!(editor.syllable_buffer().is_empty());
        assert_eq!("冊z", editor.display());
    }

    #[test]
    fn editing_mode_input_english_to_chinese_mode() {
        let mut builder = StringTableBuilder::new();
        builder.insert("冊");
        builder.insert("測");
        let string_table = builder.build();
        let mut dict_builder = StaticDictBuilder::new();
        dict_builder.insert(
            &[syl![bpmf::C, bpmf::E, bpmf::TONE4]],
            StaticDictEntry {
                wid: string_table.get_wid("冊").unwrap(),
                variant: WordVariant::Primary,
            },
        );
        let dict = dict_builder.build();
        let mut editor = EditorBuilder::new()
            .string_table(string_table)
            .static_dict(dict)
            .build();

        let keys = [
            // Switch to english mode
            CAPSLOCK_EVENT,
            map_ascii(&QWERTY_MAP, b'x'),
        ];

        let key_behaviors: Vec<_> = keys
            .iter()
            .map(|&key| editor.process_keyevent(key))
            .collect();

        assert_eq!(
            vec![EditorKeyBehavior::Absorb, EditorKeyBehavior::Commit],
            key_behaviors
        );
        assert!(editor.syllable_buffer().is_empty());
        assert_eq!("x", editor.display_commit());

        let keys = [
            // Switch to chinese mode
            CAPSLOCK_EVENT,
            map_ascii(&QWERTY_MAP, b'h'),
            map_ascii(&QWERTY_MAP, b'k'),
            map_ascii(&QWERTY_MAP, b'4'),
        ];

        let key_behaviors: Vec<_> = keys
            .iter()
            .map(|&key| editor.process_keyevent(key))
            .collect();

        assert_eq!(
            vec![
                EditorKeyBehavior::Absorb,
                EditorKeyBehavior::Absorb,
                EditorKeyBehavior::Absorb,
                EditorKeyBehavior::Absorb,
            ],
            key_behaviors
        );
        assert!(editor.syllable_buffer().is_empty());
        assert_eq!("冊", editor.display());
    }

    #[test]
    fn editing_mode_input_switch_mode_behavior() {
        let mut editor = EditorBuilder::new().build();

        editor.set_editor_options(|opt| opt.language_mode = LanguageMode::English);

        editor.process_keyevent(map_ascii(&QWERTY_MAP, b'X'));

        editor.set_editor_options(|opt| opt.language_mode = LanguageMode::Chinese);

        assert_eq!(EditorKeyBehavior::Commit, editor.last_key_behavior());
        assert_eq!("X", editor.display_commit());
    }

    #[test]
    fn editing_chinese_mode_input_special_symbol() {
        let mut builder = StringTableBuilder::new();
        builder.insert("冊");
        let string_table = builder.build();
        let mut dict_builder = StaticDictBuilder::new();
        dict_builder.insert(
            &[syl![bpmf::C, bpmf::E, bpmf::TONE4]],
            StaticDictEntry {
                wid: string_table.get_wid("冊").unwrap(),
                variant: WordVariant::Primary,
            },
        );
        let dict = dict_builder.build();
        let mut editor = EditorBuilder::new()
            .string_table(string_table)
            .static_dict(dict)
            .build();

        let keys = [
            map_ascii(&QWERTY_MAP, b'!'),
            map_ascii(&QWERTY_MAP, b'h'),
            map_ascii(&QWERTY_MAP, b'k'),
            map_ascii(&QWERTY_MAP, b'4'),
            map_ascii(&QWERTY_MAP, b'<'),
        ];

        let key_behaviors: Vec<_> = keys
            .iter()
            .map(|&key| editor.process_keyevent(key))
            .collect();

        assert_eq!(
            vec![
                EditorKeyBehavior::Absorb,
                EditorKeyBehavior::Absorb,
                EditorKeyBehavior::Absorb,
                EditorKeyBehavior::Absorb,
                EditorKeyBehavior::Absorb,
            ],
            key_behaviors
        );
        assert!(editor.syllable_buffer().is_empty());
        assert_eq!("！冊，", editor.display());
    }

    #[test]
    fn editing_chinese_mode_input_special_symbol_disabled() {
        let mut builder = StringTableBuilder::new();
        builder.insert("冊");
        let string_table = builder.build();
        let mut dict_builder = StaticDictBuilder::new();
        dict_builder.insert(
            &[syl![bpmf::C, bpmf::E, bpmf::TONE4]],
            StaticDictEntry {
                wid: string_table.get_wid("冊").unwrap(),
                variant: WordVariant::Primary,
            },
        );
        let dict = dict_builder.build();
        let mut editor = EditorBuilder::new()
            .string_table(string_table)
            .static_dict(dict)
            .build();

        editor.set_editor_options(|opt| {
            opt.auto_fullwidth_symbols = false;
            opt.auto_commit_symbols = false;
        });

        let keys = [
            map_ascii(&QWERTY_MAP, b'!'),
            map_ascii(&QWERTY_MAP, b'h'),
            map_ascii(&QWERTY_MAP, b'k'),
            map_ascii(&QWERTY_MAP, b'4'),
            map_ascii(&QWERTY_MAP, b'<'),
            map_ascii(&QWERTY_MAP, b'['),
        ];

        let key_behaviors: Vec<_> = keys
            .iter()
            .map(|&key| editor.process_keyevent(key))
            .collect();

        assert_eq!(
            vec![
                EditorKeyBehavior::Absorb,
                EditorKeyBehavior::Absorb,
                EditorKeyBehavior::Absorb,
                EditorKeyBehavior::Absorb,
                EditorKeyBehavior::Absorb,
                EditorKeyBehavior::Absorb,
            ],
            key_behaviors
        );
        assert!(editor.syllable_buffer().is_empty());
        assert_eq!("!冊<[", editor.display());
    }

    #[test]
    fn editing_mode_input_full_shape_symbol() {
        let mut editor = EditorBuilder::new().build();

        editor.shared.switch_character_form();

        let steps = [
            (CAPSLOCK_EVENT, EditorKeyBehavior::Absorb, "", "", ""),
            (
                map_ascii(&QWERTY_MAP, b'0'),
                EditorKeyBehavior::Commit,
                "",
                "",
                "０",
            ),
            (
                map_ascii(&QWERTY_MAP, b'-'),
                EditorKeyBehavior::Commit,
                "",
                "",
                "－",
            ),
        ];

        for s in steps {
            let key = s.0;
            let kb = editor.process_keyevent(key);
            assert_eq!(s.1, kb);
            assert_eq!(s.2, editor.syllable_buffer().to_string());
            assert_eq!(s.3, editor.display());
            assert_eq!(s.4, editor.display_commit());
        }
    }

    #[test]
    fn editing_mode_open_empty_symbol_table_then_bell() {
        let mut editor = EditorBuilder::new().build();

        let ev = map_ascii(&QWERTY_MAP, b'`');
        let key_behavior = editor.process_keyevent(ev);

        assert_eq!(EditorKeyBehavior::Bell, key_behavior);
        assert_eq!(syl![], editor.syllable_buffer());
    }

    #[test]
    fn collect_new_phrases_with_no_break_word() {
        let intervals = [
            Interval {
                src: Span { start: 0, end: 2 },
                start: 0,
                end: 2,
                text: "今天".into(),
            },
            Interval {
                src: Span { start: 2, end: 4 },
                start: 2,
                end: 4,
                text: "天氣".into(),
            },
            Interval {
                src: Span { start: 4, end: 6 },
                start: 4,
                end: 6,
                text: "真好".into(),
            },
        ];
        let symbols = [
            Symbol::Syllable(syl![bpmf::J, bpmf::I, bpmf::EN]),
            Symbol::Syllable(syl![bpmf::T, bpmf::I, bpmf::AN]),
            Symbol::Syllable(syl![bpmf::T, bpmf::I, bpmf::AN]),
            Symbol::Syllable(syl![bpmf::Q, bpmf::I, bpmf::TONE4]),
            Symbol::Syllable(syl![bpmf::ZH, bpmf::EN]),
            Symbol::Syllable(syl![bpmf::H, bpmf::AU, bpmf::TONE3]),
        ];
        let phrases = collect_new_words(&intervals, &symbols);
        assert_eq!(
            vec![
                (0..2, "今天".to_string()),
                (2..4, "天氣".to_string()),
                (4..6, "真好".to_string()),
            ],
            phrases
        );
    }

    #[test]
    fn collect_new_phrases_with_break_word() {
        let intervals = [
            Interval {
                src: Span { start: 0, end: 2 },
                start: 0,
                end: 2,
                text: "今天".into(),
            },
            Interval {
                src: Span { start: 2, end: 3 },
                start: 2,
                end: 3,
                text: "也".into(),
            },
            Interval {
                src: Span { start: 3, end: 4 },
                start: 3,
                end: 4,
                text: "是".into(),
            },
            Interval {
                src: Span { start: 4, end: 7 },
                start: 4,
                end: 7,
                text: "好天氣".into(),
            },
        ];
        let symbols = [
            Symbol::Syllable(syl![bpmf::J, bpmf::I, bpmf::EN]),
            Symbol::Syllable(syl![bpmf::T, bpmf::I, bpmf::AN]),
            Symbol::Syllable(syl![bpmf::I, bpmf::EH, bpmf::TONE3]),
            Symbol::Syllable(syl![bpmf::SH, bpmf::TONE4]),
            Symbol::Syllable(syl![bpmf::H, bpmf::AU, bpmf::TONE3]),
            Symbol::Syllable(syl![bpmf::T, bpmf::I, bpmf::AN]),
            Symbol::Syllable(syl![bpmf::Q, bpmf::I, bpmf::TONE4]),
        ];
        let phrases = collect_new_words(&intervals, &symbols);
        assert_eq!(
            vec![
                (0..2, "今天".to_string()),
                (2..4, "也是".to_string()),
                (4..7, "好天氣".to_string()),
            ],
            phrases
        );
    }

    #[test]
    fn collect_words_test() {
        let intervals = [
            Interval {
                src: Span { start: 0, end: 2 },
                start: 0,
                end: 2,
                text: "今天".into(),
            },
            Interval {
                src: Span { start: 2, end: 3 },
                start: 2,
                end: 3,
                text: "也".into(),
            },
            Interval {
                src: Span { start: 3, end: 4 },
                start: 3,
                end: 4,
                text: "是".into(),
            },
            Interval {
                src: Span { start: 4, end: 7 },
                start: 4,
                end: 7,
                text: "好天氣".into(),
            },
        ];
        let phrases = collect_words(&intervals);
        assert_eq!(
            vec![
                (0..2, "今天".to_string()),
                (2..3, "也".to_string()),
                (3..4, "是".to_string()),
                (4..7, "好天氣".to_string()),
            ],
            phrases
        );
    }

    /// U+E0100 is the first variation selector of an ideographic variation
    /// sequence, so 冊\u{E0100} is one character made of two codepoints.
    const IVS_CE: &str = "\u{518A}\u{E0100}";
    /// A family emoji, three emoji joined by zero width joiners.
    const ZWJ_FAMILY: &str = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}";

    #[test]
    fn editing_mode_convert_multi_codepoint_character() {
        let mut builder = StringTableBuilder::new();
        builder.insert(IVS_CE);
        builder.insert("測");
        let string_table = builder.build();
        let mut dict_builder = StaticDictBuilder::new();
        dict_builder.insert(
            &[syl![bpmf::C, bpmf::E, bpmf::TONE4]],
            StaticDictEntry {
                wid: string_table.get_wid(IVS_CE).unwrap(),
                variant: WordVariant::Primary,
            },
        );
        let dict = dict_builder.build();
        let mut editor = EditorBuilder::new()
            .string_table(string_table)
            .static_dict(dict)
            .build();

        for key in [b'h', b'k', b'4'] {
            editor.process_keyevent(map_ascii(&QWERTY_MAP, key));
        }

        assert_eq!(IVS_CE, editor.display());
        assert_eq!(1, editor.len(), "the sequence occupies one buffer position");
    }

    #[test]
    fn editing_mode_input_multi_codepoint_symbol() {
        let table = format!("{ZWJ_FAMILY}\n\u{1F1F9}\u{1F1FC}\n");
        let sym_sel = SymbolSelector::new(table.as_bytes()).expect("should parse");

        let mut builder = StringTableBuilder::new();
        builder.insert(IVS_CE);
        builder.insert("測");
        let string_table = builder.build();
        let mut dict_builder = StaticDictBuilder::new();
        dict_builder.insert(
            &[syl![bpmf::C, bpmf::E, bpmf::TONE4]],
            StaticDictEntry {
                wid: string_table.get_wid(IVS_CE).unwrap(),
                variant: WordVariant::Primary,
            },
        );
        let dict = dict_builder.build();
        let mut editor = EditorBuilder::new()
            .string_table(string_table)
            .static_dict(dict)
            .symbol_selector(sym_sel)
            .build();

        for key in [b'`', b'1'] {
            editor.process_keyevent(map_ascii(&QWERTY_MAP, key));
        }

        assert_eq!(ZWJ_FAMILY, editor.display());
        assert_eq!(1, editor.len(), "the sequence occupies one buffer position");

        editor.process_keyevent(
            KeyboardEvent::builder()
                .code(keycode::KEY_BACKSPACE)
                .ksym(keysym::SYM_BACKSPACE)
                .build(),
        );

        assert_eq!("", editor.display(), "backspace removes the whole sequence");
    }

    #[test]
    fn cursor_treats_multi_codepoint_symbol_as_one_position() {
        let table = format!("{ZWJ_FAMILY}\n");
        let sym_sel = SymbolSelector::new(table.as_bytes()).expect("should parse");

        let mut builder = StringTableBuilder::new();
        builder.insert("冊");
        builder.insert("測");
        let string_table = builder.build();
        let mut dict_builder = StaticDictBuilder::new();
        dict_builder.insert(
            &[syl![bpmf::C, bpmf::E, bpmf::TONE4]],
            StaticDictEntry {
                wid: string_table.get_wid("冊").unwrap(),
                variant: WordVariant::Primary,
            },
        );
        let dict = dict_builder.build();
        let mut editor = EditorBuilder::new()
            .string_table(string_table)
            .static_dict(dict)
            .symbol_selector(sym_sel)
            .build();

        let arrow = |code, ksym| KeyboardEvent::builder().code(code).ksym(ksym).build();

        // The emoji from the symbol table, then a Chinese character
        for key in [b'`', b'1', b'h', b'k', b'4'] {
            editor.process_keyevent(map_ascii(&QWERTY_MAP, key));
        }
        assert_eq!(format!("{ZWJ_FAMILY}冊"), editor.display());
        assert_eq!(2, editor.len());
        assert_eq!(2, editor.cursor());

        // One press of Left steps over the whole emoji, not one codepoint
        editor.process_keyevent(arrow(keycode::KEY_LEFT, keysym::SYM_LEFT));
        assert_eq!(1, editor.cursor());
        editor.process_keyevent(arrow(keycode::KEY_LEFT, keysym::SYM_LEFT));
        assert_eq!(0, editor.cursor());

        editor.process_keyevent(arrow(keycode::KEY_RIGHT, keysym::SYM_RIGHT));
        assert_eq!(1, editor.cursor());

        // Delete at the start removes every codepoint of the emoji at once
        editor.process_keyevent(arrow(keycode::KEY_LEFT, keysym::SYM_LEFT));
        editor.process_keyevent(arrow(keycode::KEY_DELETE, keysym::SYM_DELETE));
        assert_eq!("冊", editor.display());
        assert_eq!(1, editor.len());
    }

    #[test]
    fn selecting_candidate_on_multi_codepoint_symbol_does_not_panic() {
        let table = format!("{ZWJ_FAMILY}\n");
        let sym_sel = SymbolSelector::new(table.as_bytes()).expect("should parse");

        let mut builder = StringTableBuilder::new();
        builder.insert("冊");
        builder.insert("測");
        let string_table = builder.build();
        let mut dict_builder = StaticDictBuilder::new();
        dict_builder.insert(
            &[syl![bpmf::C, bpmf::E, bpmf::TONE4]],
            StaticDictEntry {
                wid: string_table.get_wid("冊").unwrap(),
                variant: WordVariant::Primary,
            },
        );
        let dict = dict_builder.build();
        let mut editor = EditorBuilder::new()
            .string_table(string_table)
            .static_dict(dict)
            .symbol_selector(sym_sel)
            .build();

        // Insert the emoji from the symbol table, then ask for candidates on it
        for key in [b'`', b'1'] {
            editor.process_keyevent(map_ascii(&QWERTY_MAP, key));
        }
        assert_eq!(ZWJ_FAMILY, editor.display());

        editor.process_keyevent(
            KeyboardEvent::builder()
                .code(keycode::KEY_DOWN)
                .ksym(keysym::SYM_DOWN)
                .build(),
        );

        // No category holds an emoji sequence, so there are no candidates and
        // the buffer is left alone
        assert_eq!(ZWJ_FAMILY, editor.display());
    }

    #[test]
    fn learn_phrase_of_multi_codepoint_characters() {
        let st = StringTable::new();
        let mut editor = EditorBuilder::new().string_table(st).build();

        let syllables = [
            syl![bpmf::C, bpmf::E, bpmf::TONE4],
            syl![bpmf::SH, bpmf::TONE4],
        ];
        let phrase = format!("{IVS_CE}\u{8A66}");

        editor
            .learn_phrase(&syllables, &phrase)
            .expect("two characters should match two syllables");

        let learned = editor
            .user_dict()
            .lookup(&syllables, LookupStrategy::Standard);
        assert_eq!(
            vec![phrase.as_str()],
            learned
                .iter()
                .map(|it| editor.string_table().get_text(it.0).unwrap())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn learn_phrase_accept_unequal_character_count() {
        let mut editor = EditorBuilder::new().build();

        let syllables = [
            syl![bpmf::C, bpmf::E, bpmf::TONE4],
            syl![bpmf::SH, bpmf::TONE4],
        ];

        assert!(editor.learn_phrase(&syllables, IVS_CE).is_ok());
    }
}
