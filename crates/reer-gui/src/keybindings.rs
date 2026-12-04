use gpui::actions;

actions!([
    /// Toggle play/pause
    TogglePlay,
    /// Skip to next track
    NextTrack,
    /// Skip to previous track
    PrevTrack,
    /// Stop playback
    StopPlayback,
    /// Shuffle the queue
    ShuffleQueue,
    /// Volume up
    VolumeUp,
    /// Volume down
    VolumeDown,
    /// Select next item in list
    SelectNext,
    /// Select previous item in list
    SelectPrev,
    /// Play the selected item
    PlaySelected,
    /// Remove selected item
    RemoveSelected,
    /// Focus the filter input
    FocusFilter,
    /// Clear the filter and focus the list
    ClearFilter,
    /// Quit the application
    Quit,
]);
