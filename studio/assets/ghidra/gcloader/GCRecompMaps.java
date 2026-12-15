package gamecubeloader.common;

import java.awt.GraphicsEnvironment;
import java.io.File;
import java.io.FileReader;
import java.io.RandomAccessFile;
import java.util.ArrayList;
import java.util.List;
import java.util.Locale;

import ghidra.program.model.listing.Program;
import ghidra.util.Msg;
import ghidra.util.task.TaskMonitor;

/**
 * Added by GCRecomp Studio: finds a game's symbol map by itself, so loading a
 * DOL never stops to ask for one.
 *
 * Where it looks, in order:
 *   1. GCRECOMP_SYMBOL_MAPS (paths separated by ';'): the maps GCRecomp Studio
 *      found and checked against this DOL. When it is set, nothing else is used.
 *   2. Next to the DOL and in the game folder around it (a disc extracted as
 *      sys\main.dol + files\): <dol name>.map, main.map, <game ID>.map, then any
 *      other .map.
 *   3. Dolphin's Maps folder: <game ID>.map (the ID is read from sys\boot.bin).
 */
public final class GCRecompMaps {
	private GCRecompMaps() {}

	/** Only a person at Ghidra's window can be asked to pick a map. */
	public static boolean mayAsk() {
		return !GraphicsEnvironment.isHeadless() && System.getenv("GCRECOMP_SYMBOL_MAPS") == null
			&& !"true".equalsIgnoreCase(System.getProperty("gcrecomp.noPrompt"));
	}

	public static SymbolLoader.LoadMapResult find(File dol, Program program, TaskMonitor monitor,
			long objectAddress, int alignment, long bssAddress, String binaryName) {
		for (var map : candidates(dol, binaryName)) {
			try (var reader = new FileReader(map)) {
				var loader = new SymbolLoader(program, monitor, reader, objectAddress, alignment, bssAddress, binaryName, true);
				var symbols = loader.ApplySymbols();
				if (symbols != null && !symbols.isEmpty()) {
					Msg.info(GCRecompMaps.class, "Symbol map loaded automatically: " + map.getAbsolutePath());
					return new SymbolLoader.LoadMapResult(true, symbols);
				}
				Msg.info(GCRecompMaps.class, "No symbols in " + map.getAbsolutePath());
			} catch (Exception e) {
				Msg.warn(GCRecompMaps.class, "Couldn't load symbol map " + map.getAbsolutePath() + ": " + e.getMessage());
			}
		}
		Msg.info(GCRecompMaps.class, "No symbol map found for " + (dol == null ? binaryName : dol.getAbsolutePath()));
		return new SymbolLoader.LoadMapResult(false, null);
	}

	static List<File> candidates(File dol, String binaryName) {
		var out = new ArrayList<File>();
		var given = System.getenv("GCRECOMP_SYMBOL_MAPS");
		if (given != null) {
			for (var p : given.split(";")) {
				var f = new File(p.trim());
				if (!p.isBlank() && f.isFile()) out.add(f);
			}
			return out;
		}
		if (dol == null) return out;
		var name = binaryName.contains(".") ? binaryName.substring(0, binaryName.lastIndexOf('.')) : binaryName;
		var dir = dol.getAbsoluteFile().getParentFile();
		// A disc extracted by Dolphin: <game>\sys\main.dol, <game>\files\...
		var game = dir != null && dir.getName().equalsIgnoreCase("sys") ? dir.getParentFile() : dir;
		var id = gameId(dir, game);
		var found = new ArrayList<File>();
		if (dir != null) walk(dir, 0, found);
		if (game != null && !game.equals(dir)) walk(game, 4, found);
		// Best names first.
		String[] best = { name.toLowerCase(Locale.ROOT) + ".map", "main.map", id == null ? null : id.toLowerCase(Locale.ROOT) + ".map" };
		for (var b : best) {
			if (b == null) continue;
			for (var f : found) {
				if (f.getName().toLowerCase(Locale.ROOT).equals(b) && !out.contains(f)) out.add(f);
			}
		}
		for (var f : found) {
			if (!out.contains(f)) out.add(f);
		}
		if (id != null) {
			var home = System.getenv("USERPROFILE");
			var appdata = System.getenv("APPDATA");
			for (var d : new String[] { home == null ? null : home + "/Documents/Dolphin Emulator/Maps",
					appdata == null ? null : appdata + "/Dolphin Emulator/Maps" }) {
				if (d == null) continue;
				var f = new File(d, id + ".map");
				if (f.isFile() && !out.contains(f)) out.add(f);
			}
		}
		return out;
	}

	private static void walk(File dir, int depth, List<File> out) {
		var files = dir.listFiles();
		if (files == null) return;
		for (var f : files) {
			var n = f.getName().toLowerCase(Locale.ROOT);
			if (f.isDirectory()) {
				// Studio output, build folders and backups aren't symbol sources.
				if (depth > 0 && !n.startsWith(".") && !n.endsWith("-decomp") && !n.equals("build")) walk(f, depth - 1, out);
			} else if (n.endsWith(".map") && !n.contains("matched") && !out.contains(f)) {
				out.add(f);
			}
		}
	}

	/** The 6-character game ID from boot.bin, if the disc's system files are there. */
	private static String gameId(File dir, File game) {
		for (var f : new File[] { dir == null ? null : new File(dir, "boot.bin"), game == null ? null : new File(game, "sys/boot.bin") }) {
			if (f == null || !f.isFile()) continue;
			try (var r = new RandomAccessFile(f, "r")) {
				var b = new byte[6];
				r.readFully(b);
				var s = new String(b, "US-ASCII");
				if (s.matches("[A-Z0-9]{6}")) return s;
			} catch (Exception e) {
				// No ID: Dolphin's map can't be found, the rest still works.
			}
		}
		return null;
	}
}
