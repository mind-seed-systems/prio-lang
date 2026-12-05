alter table prio_index.sources drop constraint sources_kind_check;
alter table prio_index.sources add constraint sources_kind_check
    check (kind in ('fs', 'github', 'local-git'));

alter table prio_index.source drop constraint source_connector_check;
alter table prio_index.source add constraint source_connector_check
    check (connector in ('fs', 'github', 'checked-document', 'catalogue-publisher', 'local-git'));
