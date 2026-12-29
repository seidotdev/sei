use rusqlite::Connection;

pub fn create_delegated_session(db: &Connection, source: &str) {
    db.execute_batch("INSERT INTO project_hosts(id,project_id,host_id,root_path,updated_at)
          SELECT 'phs_p','prj_01ARZ3NDEKTSV4RRFFQ69G5FAV',id,'/','now' FROM hosts;
        INSERT INTO checkouts(id,project_host_id,kind,root_path,created_at) VALUES('chk_p','phs_p','directory','/','now');
        INSERT INTO workspaces(id,project_id,host_id,checkout_id,title,created_at,updated_at)
          SELECT 'wks_p','prj_01ARZ3NDEKTSV4RRFFQ69G5FAV',id,'chk_p','w','now','now' FROM hosts;
        INSERT INTO segments(segment_uuid,created_at) VALUES('delegated','now');
        INSERT INTO segment_paths VALUES(3,3,NULL);").unwrap();
    db.execute("INSERT INTO agents(id,kind,parent_agent_id,workspace_id,head_segment_id,title,model_config_json,created_at,updated_at)
        VALUES(?,'session',?,'wks_p',3,'shared','{}','now','now')",(source, "agt_01ARZ3NDEKTSV4RRFFQ69G5FAV")).unwrap();
}

pub fn register_pack(
    db: &Connection,
    home: &std::path::Path,
    edit_pack: &str,
    prune: bool,
) -> std::path::PathBuf {
    use sha2::{Digest, Sha256};
    let tmp = tempfile::tempdir().unwrap();
    let pack = tmp.path().join("pack.db");
    db.execute("ATTACH ? AS pack", [pack.to_str().unwrap()])
        .unwrap();
    db.execute_batch(
        "PRAGMA pack.user_version=1;
        CREATE TABLE pack.seal_header(max_schema_version INTEGER NOT NULL);
        INSERT INTO pack.seal_header SELECT max(schema_version) FROM timeline_events WHERE segment_id=3;
        CREATE TABLE pack.timeline_events AS SELECT * FROM main.timeline_events WHERE segment_id=3;
        CREATE TABLE pack.run_steps AS SELECT * FROM main.run_steps WHERE 0;
        CREATE TABLE pack.run_signals AS SELECT * FROM main.run_signals WHERE 0;
        ",
    )
    .unwrap();
    db.execute_batch(edit_pack).unwrap();
    db.execute_batch("DETACH pack").unwrap();
    let packed = zstd::encode_all(std::fs::File::open(pack).unwrap(), 1).unwrap();
    let hash = format!("{:x}", Sha256::digest(&packed));
    let key = format!("seals/{}/{}/{}.zst", &hash[..2], &hash[2..4], hash);
    let path = home.join("blobs").join(&key);
    for dir in [
        "blobs",
        "blobs/seals",
        &format!("blobs/seals/{}", &hash[..2]),
    ] {
        sei_os::fs::folder(&home.join(dir)).unwrap();
    }
    sei_os::fs::folder(path.parent().unwrap()).unwrap();
    let _ = std::fs::remove_file(&path);
    std::io::Write::write_all(&mut sei_os::fs::create(&path).unwrap(), &packed).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    db.execute_batch(
        "BEGIN IMMEDIATE; UPDATE agents SET status='archived' WHERE head_segment_id=3",
    )
    .unwrap();
    db.execute("INSERT INTO session_seals(seal_id,agent_id,max_schema_version,segment_id,first_seq,last_seq,last_stream_seq,event_count,step_count,signal_count,blob_key,byte_len,sha256,title,outcome,usage_json,sealed_at)
      SELECT 'sel_test',agent_id,max(schema_version),3,min(seq),max(seq),max(stream_seq),count(*),0,0,?,?,?,'test','completed','{}','now' FROM timeline_events WHERE segment_id=3",
      rusqlite::params![key,i64::try_from(packed.len()).unwrap(),hash]).unwrap();
    if prune {
        db.execute("DELETE FROM timeline_events WHERE segment_id=3", [])
            .unwrap();
    }
    db.execute_batch("COMMIT;").unwrap();
    path
}
