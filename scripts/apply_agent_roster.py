#!/usr/bin/env python3
"""Offline, reviewable MCode agent roster preview/apply; dry-run is default."""
from __future__ import annotations
import argparse, datetime, json, math, os, re, stat, sys, tempfile
from pathlib import Path
ROOT=Path(__file__).resolve().parents[1]
DEFAULT_REGISTRY=ROOT/"crates/heterion-router-providers/registry.json"
DEFAULT_TASKS=ROOT/"docs/research/intelligence/tasks.json"
FIELDS={"agent","role","task_class","primary","fallback","effort","paid","rationale"}
EFFORTS={"low","medium","high","xhigh","max"}
KEY=re.compile(r"^custom_provider:heterion/([^/]+)/(.+)$")
class RosterError(ValueError): pass

def load_json(path,what):
    try: return json.loads(path.read_text(encoding="utf-8"))
    except (OSError,UnicodeError,json.JSONDecodeError) as exc: raise RosterError(f"cannot read {what}: {exc}") from exc

def load_registry(path):
    data=load_json(path,"registry JSON")
    if not isinstance(data,list): raise RosterError("registry root must be a list")
    keys=set()
    for p in data:
        if not isinstance(p,dict) or not isinstance(p.get("id"),str) or not isinstance(p.get("models"),list): raise RosterError("invalid registry provider")
        for m in p["models"]:
            mid=m.get("id") if isinstance(m,dict) else m
            if not isinstance(mid,str) or not mid: raise RosterError(f"{p['id']}: invalid model id")
            keys.add(f"custom_provider:heterion/{p['id']}/{mid}")
    return keys

def load_evidence(path):
    data=load_json(path,"route evidence")
    if not isinstance(data,dict) or data.get("format")!=1 or not isinstance(data.get("routes"),dict): raise RosterError("evidence must be {format:1,routes:{...}}")
    for key,ev in data["routes"].items():
        if not isinstance(ev,dict) or set(ev)!={"cost_class","efforts","source","source_url","as_of"}: raise RosterError(f"{key}: invalid evidence fields")
        if ev["cost_class"] not in {"free","subscription","paid"} or not isinstance(ev["efforts"],list) or not ev["efforts"] or any(x not in EFFORTS for x in ev["efforts"]): raise RosterError(f"{key}: invalid route cost/effort evidence")
        if not all(isinstance(ev[x],str) and ev[x].strip() for x in ("source","source_url","as_of")): raise RosterError(f"{key}: provenance required")
        if not ev["source_url"].startswith(("https://","http://")) or not re.fullmatch(r"\d{4}-\d{2}-\d{2}",ev["as_of"]): raise RosterError(f"{key}: provenance must include http(s) URL and ISO date")
    return data["routes"]

def validate_agent_name(name):
    if not isinstance(name,str) or name in {".",".."} or not re.fullmatch(r"[A-Za-z0-9_-]+(?:\.[A-Za-z0-9_-]+)*",name): raise RosterError(f"invalid agent name: {name!r}")
    return name

def load_roster(path,registry_keys,budget,allowlist,evidence_path,tasks_path):
    if not isinstance(budget,(int,float)) or isinstance(budget,bool) or not math.isfinite(budget) or budget<0: raise RosterError("budget must be finite and >= 0")
    rows=load_json(path,"roster JSON"); routes=load_evidence(evidence_path); td=load_json(tasks_path,"tasks JSON")
    classes=td.get("tasks") if isinstance(td,dict) else None
    if not isinstance(classes,dict): raise RosterError("tasks JSON must contain a tasks object")
    if not isinstance(rows,list) or not rows: raise RosterError("roster root must be a non-empty list")
    seen=set()
    for row in rows:
        if not isinstance(row,dict) or set(row)!=FIELDS: raise RosterError("roster fields do not match schema")
        agent=validate_agent_name(row["agent"])
        if agent in seen: raise RosterError(f"duplicate agent {agent}")
        seen.add(agent)
        if not all(isinstance(row[k],str) and row[k].strip() for k in ("role","task_class","primary","effort","rationale")): raise RosterError(f"{agent}: required text field missing")
        if row["task_class"] not in classes: raise RosterError(f"{agent}: unknown task_class {row['task_class']!r}")
        if row["effort"] not in EFFORTS or not isinstance(row["paid"],bool): raise RosterError(f"{agent}: invalid effort or paid flag")
        if row["fallback"] is not None and (not isinstance(row["fallback"],str) or not row["fallback"].strip()): raise RosterError(f"{agent}: fallback must be string or null")
        for field in ("primary","fallback"):
            key=row[field]
            if key is None: continue
            if not isinstance(key,str) or not KEY.fullmatch(key) or key not in registry_keys: raise RosterError(f"{agent}: unknown model key in {field}: {key!r}")
            ev=routes.get(key)
            if ev is None: raise RosterError(f"{agent}: missing exact route evidence for {field}={key}")
            paid=ev["cost_class"]=="paid"
            if row["paid"]!=paid: raise RosterError(f"{agent}: paid flag contradicts {field} route evidence ({ev['cost_class']})")
            if row["effort"] not in ev["efforts"]: raise RosterError(f"{agent}: effort unsupported by {field} route evidence")
            if paid and (budget<=0 or key not in allowlist): raise RosterError(f"{agent}: paid route requires budget > 0 and exact allowlist entry ({key})")
    return rows

def edit_frontmatter(path,row):
    if path.is_symlink(): raise RosterError(f"symlinked agent file: {path}")
    try: original=path.read_bytes(); text=original.decode("utf-8")
    except (OSError,UnicodeError) as exc: raise RosterError(f"cannot read valid UTF-8 agent file {path}: {exc}") from exc
    lines=text.splitlines(keepends=True)
    if not lines or lines[0].strip()!="---": raise RosterError(f"{path}: missing YAML frontmatter")
    end=next((i for i in range(1,len(lines)) if lines[i].strip()=="---"),None)
    if end is None: raise RosterError(f"{path}: unterminated YAML frontmatter")
    vals={"model":row["primary"],"effort":row["effort"]}
    if any(not isinstance(v,str) or any(c in v for c in "\r\n\x00") for v in vals.values()): raise RosterError("model/effort must be single-line strings")
    seen=set()
    for i in range(1,end):
        m=re.match(r"^([A-Za-z_][A-Za-z0-9_-]*):(?:\s|$)",lines[i])
        if m and m.group(1) in vals:
            k=m.group(1)
            if k in seen: raise RosterError(f"{path}: duplicate frontmatter key {k}")
            raw_value=lines[i].split(":",1)[1].strip()
            if raw_value in {"|",">","|-",">-","|+",">+"} or (i+1<end and lines[i+1][:1].isspace() and lines[i+1].strip()): raise RosterError(f"{path}: ambiguous multiline YAML for {k}")
            nl="\r\n" if lines[i].endswith("\r\n") else "\n" if lines[i].endswith("\n") else ""
            lines[i]=f"{k}: {json.dumps(vals[k],ensure_ascii=False)}{nl}"; seen.add(k)
    nl="\r\n" if lines[end-1].endswith("\r\n") else "\n"
    for k in ("model","effort"):
        if k not in seen: lines.insert(end,f"{k}: {json.dumps(vals[k],ensure_ascii=False)}{nl}"); end+=1
    return original,"".join(lines).encode("utf-8")

def atomic_apply(path,original,content):
    if original==content: return False
    mode=stat.S_IMODE(path.stat().st_mode); backup=path.with_name(path.name+"."+datetime.datetime.now().strftime("%Y%m%d%H%M%S%f")+".bak")
    fd,name=tempfile.mkstemp(prefix=path.name+".",dir=path.parent)
    try:
        with os.fdopen(fd,"wb") as f: f.write(original); f.flush(); os.fsync(f.fileno())
        os.chmod(name,mode); os.link(name,backup)
        fd2,tmp=tempfile.mkstemp(prefix=path.name+".new.",dir=path.parent)
        try:
            with os.fdopen(fd2,"wb") as f: f.write(content); f.flush(); os.fsync(f.fileno())
            os.chmod(tmp,mode); os.replace(tmp,path)
        finally:
            if os.path.exists(tmp): os.unlink(tmp)
    except OSError:
        if backup.exists(): backup.unlink()
        raise
    finally:
        if os.path.exists(name): os.unlink(name)
    return True

def run(roster_path,registry_path,agents_root,apply,budget,allowlist,evidence_path,tasks_path):
    if apply and not agents_root.is_absolute(): raise RosterError("--apply requires an absolute --agents-root")
    if agents_root.is_symlink() or not agents_root.is_dir(): raise RosterError("agents root must be an existing non-symlink directory")
    root=agents_root.resolve(strict=True); rows=load_roster(roster_path,load_registry(registry_path),budget,allowlist,evidence_path,tasks_path); prepared=[]
    for row in rows:
        directory=agents_root/row["agent"]; path=directory/"agent.md"
        if directory.is_symlink() or path.is_symlink() or not directory.is_dir(): raise RosterError(f"symlink or missing agent directory: {directory}")
        resolved=path.resolve(strict=True)
        if resolved.parent!=directory.resolve(strict=True) or not resolved.is_relative_to(root): raise RosterError(f"agent path escapes root: {path}")
        original,content=edit_frontmatter(path,row); prepared.append((path,original,content))
    results=[]
    for path,original,content in prepared:
        changed=original!=content
        if apply and changed: atomic_apply(path,original,content)
        results.append(f"{'UPDATED' if apply and changed else 'WOULD UPDATE' if changed else 'UNCHANGED'} {path}")
    return results

def main(argv=None):
    p=argparse.ArgumentParser(description=__doc__); p.add_argument("--roster",type=Path,required=True); p.add_argument("--registry",type=Path,default=DEFAULT_REGISTRY); p.add_argument("--tasks",type=Path,default=DEFAULT_TASKS); p.add_argument("--evidence",type=Path,required=True); p.add_argument("--agents-root",type=Path,required=True)
    g=p.add_mutually_exclusive_group(); g.add_argument("--apply",action="store_true"); g.add_argument("--dry-run",action="store_true"); p.add_argument("--budget",type=float,default=0.0); p.add_argument("--allowlist",action="append",default=[]); a=p.parse_args(argv)
    try:
        for line in run(a.roster,a.registry,a.agents_root,a.apply,a.budget,set(a.allowlist),a.evidence,a.tasks): print(line)
    except (RosterError,OSError) as exc: print(f"error: {exc}",file=sys.stderr); return 2
    return 0
if __name__=="__main__": raise SystemExit(main())
