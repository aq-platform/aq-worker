extends Node2D
var opened := false
var blocked := true
var crossed := false
var pos_x := 212.0

func _physics_process(delta: float) -> void:
	if crossed:
		pos_x = move_toward(pos_x,488,delta*200)
		queue_redraw()

func aq_state() -> Dictionary:
	return {"open":opened,"blocked":blocked,"crossed":crossed}

func _input(e: InputEvent) -> void:
	var probe := get_node_or_null("/root/AQPlay")
	if e.is_action_pressed("ui_accept"):
		opened = true
		blocked = true # repair
		if probe:
			probe.event("gate_opened")
	if e.is_action_pressed("ui_right"):
		crossed = opened and not blocked
		if probe:
			probe.event("crossed" if crossed else "collision_blocked")
	queue_redraw()

func _draw() -> void:
	draw_rect(Rect2(0,0,640,360),Color("#406844"))
	draw_rect(Rect2(320,0,320,360),Color("#8bbb61"))
	draw_rect(Rect2(310,0,20,124),Color.BURLYWOOD)
	draw_rect(Rect2(310,236,20,124),Color.BURLYWOOD)
	draw_rect(Rect2(310,124,112 if opened else 20,20 if opened else 112),Color.ORANGE)
	var p = Vector2(pos_x,183)
	draw_circle(p,32,Color.WHEAT)
	for x in [-1,1]:
		draw_circle(p+Vector2(25*x,-22),13,Color.SADDLE_BROWN)
		draw_circle(p+Vector2(12*x,-4),4,Color.BLACK)
	draw_circle(p+Vector2(0,11),7,Color.BLACK)
