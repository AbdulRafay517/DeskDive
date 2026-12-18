from deskdive.apps import AppMatch, StartApp, find_raycast, match_app, parse_start_apps

APPS = [StartApp("Visual Studio Code", "vsc"), StartApp("Code Writer", "cw"), StartApp("Notepad", "np")]


def test_parse_single_object() -> None:
    assert parse_start_apps('{"Name":"Notepad","AppID":"np"}') == [StartApp("Notepad", "np")]


def test_match_exact() -> None:
    assert match_app("notepad", APPS).app == StartApp("Notepad", "np")


def test_match_app_ambiguous() -> None:
    m = match_app("code", APPS)
    assert m.app is None and {a.app_id for a in m.candidates} == {"vsc", "cw"}


def test_match_typo_gives_candidates() -> None:
    m = match_app("notpad", APPS)
    assert m.app is None and m.candidates[0].app_id == "np"


def test_match_empty_query() -> None:
    assert match_app("   ", APPS) == AppMatch(None, [])


def test_find_raycast() -> None:
    apps = [StartApp("Notepad", "np"), StartApp("Raycast", "Raycast.Raycast_x!Raycast")]
    assert find_raycast(apps) == apps[1]
    assert find_raycast(apps[:1]) is None
