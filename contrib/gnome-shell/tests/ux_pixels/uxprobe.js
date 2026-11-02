// uxprobe: the GNOME Shell side of the V0a pixel harness (uxsession.sh).
//
// Every 100 ms it writes the shell's own view to $UXPROBE_OUT/desk.json (one JSON object, replaced atomically): the
// monitor's scale and logical rectangle, the work area, and per window its id, title, wm_class, client type
// (0 Wayland, 1 X11), frame rect and buffer rect (logical px), maximised / fullscreen / focus state. It answers one
// command at a time from $UXPROBE_OUT/cmd ("SEQ VERB ARGS..."), writing "SEQ RESULT" to $UXPROBE_OUT/cmd.done:
//   shot FILE X Y W H    Shell.Screenshot.screenshot_area of the logical rect (X, Y, W, H): a PNG of W*S x H*S px,
//                        no cursor (the code path of org.gnome.Shell.Screenshot); the reply comes when it is written
//   move ID X Y          MetaWindow.move_frame (the frame rect's position, logical px)
//   activate ID          MetaWindow.activate (raise and focus)
//   max ID / unmax ID    MetaWindow.maximize / unmaximize
// The overview is hidden once the startup animation is over. The probe never reads text off the screen.
// SPDX-License-Identifier: MIT
import GLib from 'gi://GLib';
import Gio from 'gi://Gio';
import Shell from 'gi://Shell';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';

const DIR = GLib.getenv('UXPROBE_OUT') || '/tmp';

function isMax(w) {
    try {
        return typeof w.is_maximized === 'function' ? w.is_maximized() : w.get_maximized() === 3;
    } catch (e) {
        return false;
    }
}

function rect(r) {
    return [r.x, r.y, r.width, r.height];
}

export default class UxProbe extends Extension {
    enable() {
        this._started = !Main.layoutManager._startingUp;
        if (!this._started)
            Main.layoutManager.connectObject('startup-complete', () => (this._started = true), this);
        this._busy = false;
        this._id = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 100, () => {
            try {
                this._tick();
            } catch (e) {
                log('uxprobe: ' + e);
            }
            return GLib.SOURCE_CONTINUE;
        });
    }

    _tick() {
        if (this._started && Main.overview.visible && !Main.overview.animationInProgress)
            Main.overview.hide();
        const wins = global.get_window_actors().map(a => a.meta_window).filter(w => w);
        const list = wins.map(w => ({
            id: w.get_id(), title: w.get_title(), wm_class: w.get_wm_class(), type: w.get_client_type(),
            frame: rect(w.get_frame_rect()), buffer: rect(w.get_buffer_rect()), max: isMax(w),
            fs: !!w.is_fullscreen(), focus: w.has_focus(),
        }));
        const mon = Main.layoutManager.primaryMonitor;
        let work = null;
        try {
            work = rect(Main.layoutManager.getWorkAreaForMonitor(Main.layoutManager.primaryIndex));
        } catch (e) { /* before the layout exists */ }
        const desk = {
            started: this._started, overview: Main.overview.visible, scale: global.display.get_monitor_scale(0),
            mon: mon ? [mon.x, mon.y, mon.width, mon.height] : null, work, windows: list,
        };
        GLib.file_set_contents(DIR + '/desk.json', JSON.stringify(desk) + '\n');
        if (this._busy)
            return;
        const f = Gio.File.new_for_path(DIR + '/cmd');
        if (!f.query_exists(null))
            return;
        const [, c] = f.load_contents(null);
        f.delete(null);
        const words = new TextDecoder().decode(c).trim().split(/\s+/);
        const seq = words.shift();
        const verb = words.shift();
        const reply = text => GLib.file_set_contents(DIR + '/cmd.done', seq + ' ' + text + '\n');
        if (verb === 'shot') {
            const [file, x, y, w, h] = [words[0], +words[1], +words[2], +words[3], +words[4]];
            const stream = Gio.File.new_for_path(file).replace(null, false, Gio.FileCreateFlags.NONE, null);
            this._busy = true;
            new Shell.Screenshot().screenshot_area(x, y, w, h, stream, (o, res) => {
                let ok = 'ok';
                try {
                    o.screenshot_area_finish(res);
                } catch (e) {
                    ok = 'fail ' + e;
                }
                stream.close(null);
                this._busy = false;
                reply(ok);
            });
            return;
        }
        const w = wins.find(win => String(win.get_id()) === words[0]);
        if (!w) {
            reply('nowindow');
            return;
        }
        try {
            if (verb === 'move')
                w.move_frame(true, +words[1], +words[2]);
            else if (verb === 'activate')
                w.activate(global.get_current_time());
            else if (verb === 'max')
                w.maximize();
            else if (verb === 'unmax')
                w.unmaximize();
            else {
                reply('unknown ' + verb);
                return;
            }
            reply('ok');
        } catch (e) {
            reply('fail ' + e);
        }
    }

    disable() {
        GLib.source_remove(this._id);
        Main.layoutManager.disconnectObject(this);
    }
}
