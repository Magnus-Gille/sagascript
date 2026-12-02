use super::Language;

/// One of Klang AI's Pianissimo checkpoints. Each serves exactly one language;
/// they share Parakeet TDT v3's architecture and tokenizer, so the engine
/// hosts load every one of them the same way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PianissimoModel {
    Swedish,
    Danish,
    Norwegian,
}

impl PianissimoModel {
    pub const ALL: [PianissimoModel; 3] = [
        PianissimoModel::Swedish,
        PianissimoModel::Danish,
        PianissimoModel::Norwegian,
    ];

    /// Identifier in the settings file, the CLI and the frontend.
    pub fn id(self) -> &'static str {
        match self {
            PianissimoModel::Swedish => "pianissimo-sv",
            PianissimoModel::Danish => "pianissimo-da",
            PianissimoModel::Norwegian => "pianissimo-no",
        }
    }

    /// The name every list and message shows: the language is part of it, since
    /// the checkpoints are separate downloads that each serve one language.
    pub fn display_name(self) -> &'static str {
        match self {
            PianissimoModel::Swedish => "Pianissimo Swedish",
            PianissimoModel::Danish => "Pianissimo Danish",
            PianissimoModel::Norwegian => "Pianissimo Norwegian",
        }
    }

    /// The model with this identifier, if any.
    pub fn from_id(id: &str) -> Option<PianissimoModel> {
        Self::ALL.into_iter().find(|model| model.id() == id)
    }

    /// The only language this model transcribes.
    pub fn language(self) -> Language {
        match self {
            PianissimoModel::Swedish => Language::Swedish,
            PianissimoModel::Danish => Language::Danish,
            PianissimoModel::Norwegian => Language::Norwegian,
        }
    }

    /// Whether "Recommended" / Auto resolves to this model where Pianissimo runs.
    /// Norwegian is offered but opt-in for now: existing Norwegian profiles on
    /// Auto would otherwise lose a working NB-Whisper model to a 640 MB download
    /// (it also covers Bokmål only, not Nynorsk). Flipping it needs a lineup
    /// migration like the Swedish one.
    pub fn is_recommended(self) -> bool {
        !matches!(self, PianissimoModel::Norwegian)
    }

    /// The Pianissimo model for `language`, if Klang publishes one.
    pub fn for_language(language: Language) -> Option<PianissimoModel> {
        Self::ALL
            .into_iter()
            .find(|model| model.language() == language)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_round_trip_and_name_their_language() {
        for model in PianissimoModel::ALL {
            assert_eq!(PianissimoModel::from_id(model.id()), Some(model));
            assert_eq!(PianissimoModel::for_language(model.language()), Some(model));
            assert!(model.id().ends_with(model.language().id()));
            // Each checkpoint is told apart by its language in every list.
            assert_eq!(
                model.display_name(),
                format!("Pianissimo {}", model.language().display_name())
            );
        }
        assert!(PianissimoModel::Swedish.is_recommended());
        assert!(PianissimoModel::Danish.is_recommended());
        assert!(!PianissimoModel::Norwegian.is_recommended());
        assert_eq!(PianissimoModel::from_id("pianissimo"), None);
        assert_eq!(PianissimoModel::for_language(Language::Finnish), None);
        assert_eq!(PianissimoModel::for_language(Language::Auto), None);
    }
}
