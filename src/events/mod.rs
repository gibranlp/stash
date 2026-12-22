use std::thread;
use std::time::Duration;
use crossterm::event::{self, Event as CrossEvent, KeyEvent};

#[derive(Debug, Clone)]
pub enum Event {
    Key(KeyEvent),
    Paste(String),
    Resize,
    Tick,
    AudioFinished,
    MediaPlayPause,
    MediaPlay,
    MediaPause,
    MediaNext,
    MediaPrev,
    MediaSeek(souvlaki::SeekDirection, std::time::Duration),
    MediaSetPosition(std::time::Duration),
    LibraryChanged,
    ThemeChanged,
}

pub fn spawn_event_handler(tx: std::sync::mpsc::Sender<Event>) -> impl FnOnce() {
    let (stop_input, input_stop) = std::sync::mpsc::channel();
    let input_tx = tx.clone();
    let input_thread = thread::spawn(move || {
        while matches!(input_stop.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)) {
            if let Ok(has_event) = event::poll(Duration::from_millis(50))
                && has_event {
                    match event::read() {
                        Ok(CrossEvent::Key(key_event)) => {
                            let _ = input_tx.send(Event::Key(key_event));
                        }
                        Ok(CrossEvent::Paste(content)) => {
                            let _ = input_tx.send(Event::Paste(content));
                        }
                        Ok(CrossEvent::Resize(_, _)) => {
                            let _ = input_tx.send(Event::Resize);
                        }
                        _ => {}
                    }
                }
        }
    });

    let tick_tx = tx;
    thread::spawn(move || {
        loop {
            thread::sleep(Duration::from_millis(50));
            if tick_tx.send(Event::Tick).is_err() {
                break;
            }
        }
    });

    move || {
        let _ = stop_input.send(());
        let _ = input_thread.join();
    }
}
