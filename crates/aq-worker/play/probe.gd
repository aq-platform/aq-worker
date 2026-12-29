extends Node
# Only installed in the private materialized test tree.
var bus := ""
var journal: Array = []
var cursor := 0
var busy := false
var poll := 0.0

func event(kind: String, data: Dictionary = {}) -> void:
	cursor += 1
	journal.append({"seq":cursor,"tick":Engine.get_physics_frames(),"type":kind,"data":data})
	if journal.size() > 1024:
		journal.pop_front()

func _ready() -> void:
	process_mode = Node.PROCESS_MODE_ALWAYS
	bus = OS.get_cmdline_user_args()[0]
	call_deferred("announce")

func announce() -> void:
	await get_tree().physics_frame
	event("ready")
	reply("ready", {"version":Engine.get_version_info().string,"renderer":RenderingServer.get_current_rendering_method()})

func reply(id: String, value: Dictionary) -> void:
	value.tick = Engine.get_physics_frames()
	value.frame = Engine.get_frames_drawn()
	var file := FileAccess.open(bus + "/writing",FileAccess.WRITE)
	file.store_string(JSON.stringify(value))
	file.close()
	DirAccess.rename_absolute(bus + "/writing",bus + "/" + id + ".json")

func _process(delta: float) -> void:
	if busy:
		return
	poll += delta
	if poll < 0.02:
		return
	poll = 0
	var path := bus + "/request"
	if not FileAccess.file_exists(path):
		return
	busy = true
	var q = JSON.parse_string(FileAccess.get_file_as_string(path))
	DirAccess.remove_absolute(path)
	var result: Dictionary = await command(q)
	reply(q.id,result)
	busy = false

func command(q: Dictionary) -> Dictionary:
	var scene = get_tree().current_scene
	match q.op:
		"state":
			if scene and scene.has_method("aq_state"):
				return {"state":scene.aq_state()}
			return {"state":{"scene":scene.scene_file_path if scene else ""}}
		"events":
			return {"events":journal.filter(func(e): return e.seq > q.since).slice(0,500),
				"latest":cursor,"dropped":max(0,cursor-journal.size()-int(q.since))}
		"input":
			if not InputMap.has_action(q.action):
				return {"error":"unknown action"}
			var key := InputEventAction.new()
			key.action = q.action
			key.pressed = true
			Input.parse_input_event(key)
			for i in range(int(q.ticks)):
				await get_tree().physics_frame
			key.pressed = false
			Input.parse_input_event(key)
			await get_tree().physics_frame
			return {"action":q.action}
		"wait":
			for i in range(int(q.ticks)):
				await get_tree().physics_frame
			return {}
		"perf":
			var frame_ms := []
			var last := Time.get_ticks_usec()
			for i in range(int(q.frames)):
				await RenderingServer.frame_post_draw
				var now := Time.get_ticks_usec()
				if i > 0:
					frame_ms.append((now-last)/1000.0)
				last = now
			frame_ms.sort()
			return {"p50_ms":frame_ms[int(frame_ms.size()*0.5)],"p95_ms":frame_ms[int(frame_ms.size()*0.95)],
				"p99_ms":frame_ms[int(frame_ms.size()*0.99)],"memory":Performance.get_monitor(Performance.MEMORY_STATIC),
				"draws":Performance.get_monitor(Performance.RENDER_TOTAL_DRAW_CALLS_IN_FRAME)}
		"shot","clip":
			var frames := []
			var sheet: Image
			var count := int(q.count)
			var start := Time.get_ticks_msec()
			if q.has("action") and not InputMap.has_action(q.action):
				return {"error":"unknown clip action"}
			for i in range(count):
				if i == 1 and q.has("action"):
					var trigger := InputEventAction.new()
					trigger.action = q.action
					trigger.pressed = true
					Input.parse_input_event(trigger)
					await get_tree().physics_frame
					trigger.pressed = false
					Input.parse_input_event(trigger)
				var delay := start + int(i*1000/q.fps) - Time.get_ticks_msec()
				if delay > 0:
					await get_tree().create_timer(delay/1000.0,true,false,true).timeout
				await RenderingServer.frame_post_draw
				var im := get_viewport().get_texture().get_image()
				if im == null or im.is_empty():
					return {"error":"no rendered pixels"}
				im.convert(Image.FORMAT_RGB8)
				if q.op == "clip":
					im.resize(320,180,Image.INTERPOLATE_BILINEAR)
					if not sheet:
						sheet = Image.create(960,180*ceili(count/3.0),false,Image.FORMAT_RGB8)
					sheet.blit_rect(im,Rect2i(0,0,320,180),Vector2i((i%3)*320,floori(i/3.0)*180))
				elif im.get_width()>1920 or im.get_height()>1080:
					return {"error":"viewport too large"}
				frames.append({"ms":Time.get_ticks_msec()-start,"tick":Engine.get_physics_frames()})
				if im.save_png(bus + "/" + q.id + "-" + str(i) + ".png") != OK:
					return {"error":"capture failed"}
			if sheet:
				sheet.save_png(bus + "/" + q.id + "-sheet.png")
			return {"frames":frames}
	return {"error":"unknown runtime command"}
